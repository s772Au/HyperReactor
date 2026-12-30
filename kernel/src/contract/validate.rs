//! Whole-configuration validation.
//!
//! Every rule in the registry's `rule` column is enforced here, including the
//! cross-field ones. `validate` reports all violations, never only the first.

use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

use super::config::{
    BlockKind, BlockSpec, BUILTIN_GUARDS, Capture, Context, ENCODINGS, GuardKind, Identity,
    Inference, Input, KERNEL_PROGRAM_ID, LIFECYCLE_VERBS, Limits, Output, Policy, Protocol,
    RpmClass, SampleAt, Schedule, SourceConfig, SourceKind, TargetConfig, TargetKind, ToolSearch,
    TriggerConfig, VIEW_MAX_FPS_LIMIT, VIEW_MAX_PURE_ROUNDS_LIMIT, VIEW_MAX_TTL_MS_LIMIT,
    VIEW_MAX_TTL_TURNS_LIMIT, VIEW_MAX_WINDOW_MS_LIMIT, VIEW_MODES, Validity, View,
};
use super::field::{FieldPath, FieldType, NodeKind, classify, lookup};

/// Longest free text, in bytes.
pub const MAX_TEXT: usize = 64 * 1024;
/// Longest identifier, in bytes.
pub const MAX_NAME: usize = 128;

/// Longest list per canonical path. A delta from a model must be bounded.
pub const LIST_CAPS: &[(&str, usize)] = &[
    ("input.blocks", 32),
    ("capture.feeds", 8),
    ("identity.labels", 32),
    ("input.tools.tail", 64),
    ("output.actions", 64),
    ("output.macros", 64),
    ("output.lifecycle", 64),
    ("capture.feeds[*].formats", 9),
    ("context.edit", 64),
    ("validity.guards", 16),
];

/// The cap of the list at a path, if it has one.
pub fn list_cap(path: &FieldPath) -> Option<usize> {
    LIST_CAPS
        .iter()
        .find(|(name, _)| path.matches_wildcard(name))
        .map(|(_, cap)| *cap)
}

/// The violation of a list that is longer than its cap. The delta uses the
/// same violation before it grows anything.
pub fn array_too_long(path: &str, len: usize, cap: usize) -> Violation {
    violation(
        path,
        "array.too_long",
        format!("at most {cap} items, got {len}"),
    )
}

/// One broken rule. `path` is a canonical path, `rule` a stable identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub path: String,
    pub rule: &'static str,
    pub message: String,
}

fn violation(path: impl Into<String>, rule: &'static str, message: impl Into<String>) -> Violation {
    Violation {
        path: path.into(),
        rule,
        message: message.into(),
    }
}

fn non_blank(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `n` or `n.g` with positive integers, the part after `T`.
fn instance_number(text: &str) -> bool {
    let (n, g) = text.split_once('.').unwrap_or((text, "1"));
    let positive = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u64>().is_ok_and(|v| v > 0)
    };
    positive(n) && positive(g)
}

fn anchor_ok(anchor: &str) -> bool {
    if anchor == "base" || anchor == "self" {
        return true;
    }
    if let Some(id) = anchor.strip_prefix("node:") {
        return non_blank(id);
    }
    if let Some(rest) = anchor.strip_prefix('T') {
        return instance_number(rest);
    }
    if let Some(id) = anchor.strip_prefix('C') {
        return !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// `P17.validate`: at least two dot separated identifiers.
fn program_ref_ok(text: &str) -> bool {
    let mut parts = 0;
    for part in text.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
        parts += 1;
    }
    parts >= 2
}

fn names(path: &str, rule: &'static str, items: &[String], out: &mut Vec<Violation>) {
    let mut seen = BTreeSet::new();
    for (i, name) in items.iter().enumerate() {
        if !non_blank(name) {
            out.push(violation(
                format!("{path}[{i}]"),
                rule,
                "name must be non-empty without whitespace",
            ));
        }
        if !seen.insert(name.as_str()) {
            out.push(violation(
                format!("{path}[{i}]"),
                rule,
                format!("duplicate name `{name}`"),
            ));
        }
    }
}

fn positive_u32(path: &str, rule: &'static str, value: Option<u32>, out: &mut Vec<Violation>) {
    if value == Some(0) {
        out.push(violation(path, rule, "must be at least 1 when present"));
    }
}

fn positive_u64(path: &str, rule: &'static str, value: Option<u64>, out: &mut Vec<Violation>) {
    if value == Some(0) {
        out.push(violation(path, rule, "must be at least 1 when present"));
    }
}

fn identity(identity: &Identity, out: &mut Vec<Violation>) {
    if !identity.id.is_empty()
        && !identity
            .id
            .strip_prefix('T')
            .is_some_and(instance_number)
    {
        out.push(violation(
            "identity.id",
            "identity.id.format",
            "expected an empty string, `T<n>` or `T<n>.<g>`",
        ));
    }
    if !identity.owner.chars().all(|c| !c.is_whitespace() && !c.is_control()) {
        out.push(violation(
            "identity.owner",
            "identity.owner.format",
            "no whitespace or control characters",
        ));
    }
    if let Some(group) = &identity.group
        && !non_blank(group)
    {
        out.push(violation(
            "identity.group",
            "identity.group.format",
            "must be non-empty without whitespace when present",
        ));
    }
    names("identity.labels", "identity.labels.format", &identity.labels, out);
}

fn source(source: &SourceConfig, out: &mut Vec<Violation>) {
    let periodic = source.kind == SourceKind::Periodic;
    match source.kind {
        SourceKind::Once => {
            if source.at_ms.is_none() {
                out.push(violation(
                    "source.at_ms",
                    "source.once.needs_at",
                    "a one-shot source needs at_ms",
                ));
            }
        }
        SourceKind::Periodic => {
            if source.period_ms.is_none() {
                out.push(violation(
                    "source.period_ms",
                    "source.periodic.needs_period",
                    "a periodic source needs period_ms",
                ));
            } else if source.period_ms == Some(0) {
                out.push(violation(
                    "source.period_ms",
                    "source.periodic.period_positive",
                    "period_ms must be at least 1",
                ));
            }
        }
        SourceKind::Condition => {
            if source.condition.is_none() {
                out.push(violation(
                    "source.condition",
                    "source.condition.required",
                    "a condition source needs the condition object",
                ));
            }
        }
        SourceKind::Signal => {
            if source.signal.is_none() {
                out.push(violation(
                    "source.signal",
                    "source.signal.required",
                    "a signal source needs the signal object",
                ));
            }
        }
        SourceKind::External => {
            if source.external.is_none() {
                out.push(violation(
                    "source.external",
                    "source.external.required",
                    "an external source needs the external object",
                ));
            }
        }
        SourceKind::FrameChange => {
            if source.frame_change.is_none() {
                out.push(violation(
                    "source.frame_change",
                    "source.frame_change.required",
                    "a frame_change source needs the frame_change object with feed and timings",
                ));
            }
        }
    }
    if source.kind != SourceKind::Once && source.at_ms.is_some() {
        out.push(violation(
            "source.at_ms",
            "source.at_ms.only_once",
            "at_ms is only meaningful for a one-shot source",
        ));
    }
    if !periodic {
        for (path, value) in [
            ("source.first_ms", source.first_ms),
            ("source.period_ms", source.period_ms),
            ("source.jitter_ms", source.jitter_ms),
        ] {
            if value.is_some() {
                out.push(violation(
                    path,
                    "source.periodic_only",
                    "only a periodic source carries phase and period",
                ));
            }
        }
    }
    if let (Some(jitter), Some(period)) = (source.jitter_ms, source.period_ms)
        && jitter >= period
    {
        out.push(violation(
            "source.jitter_ms",
            "source.jitter.below_period",
            "jitter_ms must be smaller than period_ms",
        ));
    }
    for (present, expected, path) in [
        (source.condition.is_some(), SourceKind::Condition, "source.condition"),
        (source.signal.is_some(), SourceKind::Signal, "source.signal"),
        (source.external.is_some(), SourceKind::External, "source.external"),
        (source.frame_change.is_some(), SourceKind::FrameChange, "source.frame_change"),
    ] {
        if present && source.kind != expected {
            out.push(violation(
                path,
                "source.object.kind",
                format!("the object is only meaningful for kind={expected}"),
            ));
        }
    }
    if let Some(condition) = &source.condition
        && !non_blank(&condition.r#ref)
    {
        out.push(violation(
            "source.condition.ref",
            "source.condition.ref.format",
            "must be non-empty without whitespace",
        ));
    }
    if let Some(signal) = &source.signal
        && !non_blank(&signal.name)
    {
        out.push(violation(
            "source.signal.name",
            "source.signal.name.format",
            "must be non-empty without whitespace",
        ));
    }
    if let Some(external) = &source.external
        && !non_blank(&external.channel)
    {
        out.push(violation(
            "source.external.channel",
            "source.external.channel.format",
            "must be non-empty without whitespace",
        ));
    }
    if source.call_only == Some(true) && source.kind != SourceKind::Signal {
        out.push(violation(
            "source.call_only",
            "source.call_only.only_signal",
            "only a signal source can be call-only",
        ));
    }
    if let Some(change) = &source.frame_change {
        if change.feed == 0 {
            out.push(violation(
                "source.frame_change.feed",
                "source.frame_change.feed.positive",
                "a frame_change source needs the id of one of its own capture feeds",
            ));
        }
        if change.settle_ms > 5_000 {
            out.push(violation(
                "source.frame_change.settle_ms",
                "source.frame_change.settle_ms.range",
                "settle_ms must be between 0 and 5000",
            ));
        }
        if !(1..=10_000).contains(&change.max_wait_ms) {
            out.push(violation(
                "source.frame_change.max_wait_ms",
                "source.frame_change.max_wait_ms.range",
                "max_wait_ms must be between 1 and 10000",
            ));
        }
        if change.cooldown_ms > 60_000 {
            out.push(violation(
                "source.frame_change.cooldown_ms",
                "source.frame_change.cooldown_ms.range",
                "cooldown_ms must be between 0 and 60000",
            ));
        }
    }
    // A call-only endpoint is reached by handle, and the handle-addressed form
    // reaches a contract instance only when its signal name is `*` or empty;
    // an empty name is refused already. Any other name would be an endpoint
    // that nothing can reach.
    if source.kind == SourceKind::Signal
        && source.call_only == Some(true)
        && !source.signal.as_ref().is_some_and(|signal| signal.name == "*")
    {
        out.push(violation(
            "source.call_only",
            "source.call_only.only_star",
            "a call-only endpoint needs the signal name `*`, which the handle-addressed call reaches",
        ));
    }
}

fn schedule(schedule: &Schedule, out: &mut Vec<Violation>) {
    positive_u32(
        "schedule.max_inflight",
        "schedule.max_inflight.positive",
        schedule.max_inflight,
        out,
    );
    let catch_up = schedule.missed == super::config::Missed::CatchUp;
    match schedule.max_catch_up {
        None if catch_up => out.push(violation(
            "schedule.max_catch_up",
            "schedule.max_catch_up.required",
            "missed=catch_up needs max_catch_up",
        )),
        Some(0) => out.push(violation(
            "schedule.max_catch_up",
            "schedule.max_catch_up.positive",
            "must be at least 1 when present",
        )),
        Some(_) if !catch_up => out.push(violation(
            "schedule.max_catch_up",
            "schedule.max_catch_up.only_catch_up",
            "max_catch_up is only meaningful for missed=catch_up",
        )),
        _ => {}
    }
}

fn limits(limits: &Limits, source: &SourceConfig, target: &TargetConfig, out: &mut Vec<Violation>) {
    positive_u32("limits.max_fires", "limits.max_fires.positive", limits.max_fires, out);
    if source.kind == SourceKind::Once && limits.max_fires.is_some_and(|n| n != 1) {
        out.push(violation(
            "limits.max_fires",
            "limits.max_fires.once",
            "a one-shot source fires at most once",
        ));
    }
    positive_u64(
        "limits.expires_at_us",
        "limits.expires_at_us.positive",
        limits.expires_at_us,
        out,
    );
    if limits.max_fires.is_none() && limits.expires_at_us.is_none() {
        out.push(violation(
            "limits",
            "limits.unbounded",
            "at least one of max_fires and expires_at_us must bound the instance",
        ));
    }

    let llm = target.kind == TargetKind::Llm;
    let periodic = source.kind == SourceKind::Periodic;
    let class = limits.budget.rpm_class;
    // A periodic Trigger reserves, every other source shares the remainder,
    // a program or macro target draws no model quota, and voice has its own
    // reservation.
    let expected = if llm && periodic {
        RpmClass::Reserved
    } else if llm && source.kind == SourceKind::External && class == RpmClass::Voice {
        RpmClass::Voice
    } else {
        RpmClass::Shared
    };
    if class != expected {
        out.push(violation(
            "limits.budget.rpm_class",
            "limits.budget.rpm_class.mismatch",
            format!(
                "this source and target need rpm_class={expected}; voice additionally requires kind=external"
            ),
        ));
    }
    if limits.budget.burst.is_some() {
        positive_u32(
            "limits.budget.burst",
            "limits.budget.burst.positive",
            limits.budget.burst,
            out,
        );
        if !llm {
            out.push(violation(
                "limits.budget.burst",
                "limits.budget.burst.llm_only",
                "only a model target draws model quota",
            ));
        }
        if class == RpmClass::Voice {
            out.push(violation(
                "limits.budget.burst",
                "limits.budget.burst.not_voice",
                "the voice reservation cannot be borrowed or raised",
            ));
        }
    }
    if limits.budget.burst_ttl_ms.is_some() {
        positive_u64(
            "limits.budget.burst_ttl_ms",
            "limits.budget.burst_ttl_ms.positive",
            limits.budget.burst_ttl_ms,
            out,
        );
        if limits.budget.burst.is_none() {
            out.push(violation(
                "limits.budget.burst_ttl_ms",
                "limits.budget.burst_ttl_ms.needs_burst",
                "a lifetime needs burst",
            ));
        }
    }
}

fn target(target: &TargetConfig, out: &mut Vec<Violation>) {
    let program = target.kind == TargetKind::Program;
    let macro_target = target.kind == TargetKind::Macro;
    match &target.program {
        None if program => out.push(violation(
            "target.program",
            "target.program.required",
            "a program target needs the program object",
        )),
        Some(_) if !program => out.push(violation(
            "target.program",
            "target.program.only_program",
            "the program object is only meaningful for kind=program",
        )),
        Some(p) => {
            if p.id == 0 {
                out.push(violation(
                    "target.program.id",
                    "target.program.id.positive",
                    "program id 0 is reserved for unset",
                ));
            }
            positive_u64(
                "target.program.version",
                "target.program.version.positive",
                p.version,
                out,
            );
            if p.function.is_empty()
                || !p.function.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                out.push(violation(
                    "target.program.function",
                    "target.program.function.format",
                    "a program target needs a function name of letters, digits and underscores",
                ));
            }
            if target.exclusive_instance && p.id == KERNEL_PROGRAM_ID {
                out.push(violation(
                    "target.exclusive_instance",
                    "target.exclusive_instance.kernel",
                    "Kernel Programs run in process and have no exclusive instance",
                ));
            }
        }
        None => {}
    }
    match &target.r#macro {
        None if macro_target => out.push(violation(
            "target.macro",
            "target.macro.required",
            "a macro target needs the macro object",
        )),
        Some(_) if !macro_target => out.push(violation(
            "target.macro",
            "target.macro.only_macro",
            "the macro object is only meaningful for kind=macro",
        )),
        Some(m) => {
            if m.id == 0 {
                out.push(violation(
                    "target.macro.id",
                    "target.macro.id.positive",
                    "macro id 0 is reserved for unset",
                ));
            }
            positive_u64(
                "target.macro.version",
                "target.macro.version.positive",
                m.version,
                out,
            );
        }
        None => {}
    }
    if target.exclusive_instance && !program {
        out.push(violation(
            "target.exclusive_instance",
            "target.exclusive_instance.program_only",
            "only a program target can have an exclusive instance",
        ));
    }
    if target.policy != Policy::Inherit && !program {
        out.push(violation(
            "target.policy",
            "target.policy.program_only",
            "only a program target has an event queue policy",
        ));
    }
}

fn inference(inference: &Inference, target: &TargetConfig, out: &mut Vec<Violation>) {
    let defaults = Inference::default();
    if target.kind != TargetKind::Llm {
        for (path, value, default) in [
            ("inference.model", inference.model.is_some(), defaults.model.is_some()),
            ("inference.provider", inference.provider.is_some(), defaults.provider.is_some()),
            ("inference.effort", inference.effort != defaults.effort, false),
            ("inference.protocol", inference.protocol != defaults.protocol, false),
            ("inference.max_output", inference.max_output.is_some(), defaults.max_output.is_some()),
            (
                "inference.target_ttfa_ms",
                inference.target_ttfa_ms.is_some(),
                defaults.target_ttfa_ms.is_some(),
            ),
            ("inference.tool_search", inference.tool_search != defaults.tool_search, false),
        ] {
            if value != default {
                out.push(violation(
                    path,
                    "inference.llm_only",
                    "inference settings only apply to a model target",
                ));
            }
        }
        return;
    }
    for (path, value) in [
        ("inference.model", &inference.model),
        ("inference.provider", &inference.provider),
    ] {
        if let Some(text) = value
            && !non_blank(text)
        {
            out.push(violation(
                path,
                "inference.name.format",
                "must be non-empty without whitespace when present",
            ));
        }
    }
    positive_u32(
        "inference.max_output",
        "inference.max_output.positive",
        inference.max_output,
        out,
    );
    positive_u32(
        "inference.target_ttfa_ms",
        "inference.target_ttfa_ms.positive",
        inference.target_ttfa_ms,
        out,
    );
    if inference.tool_search == ToolSearch::On && inference.protocol != Protocol::Functions {
        out.push(violation(
            "inference.tool_search",
            "inference.tool_search.functions",
            "tool search needs protocol=functions",
        ));
    }
}

fn context(context: &Context, out: &mut Vec<Violation>) {
    if !anchor_ok(&context.anchor) {
        out.push(violation(
            "context.anchor",
            "context.anchor.format",
            "expected base, self, T<n>[.<g>], C<digits> or node:<id>",
        ));
    }
    if let Some(n) = context.rewind_after
        && !(1..=100).contains(&n)
    {
        out.push(violation(
            "context.rewind_after",
            "context.rewind_after.range",
            "must be between 1 and 100 commits",
        ));
    }
    let gates = [
        ("context.rewind_gate.tokens", context.rewind_gate.tokens),
        ("context.rewind_gate.bytes", context.rewind_gate.bytes),
        ("context.rewind_gate.turns", context.rewind_gate.turns),
    ];
    if gates.iter().filter(|(_, v)| v.is_some()).count() > 1 {
        out.push(violation(
            "context.rewind_gate",
            "context.rewind_gate.single",
            "at most one accumulation gate may be set",
        ));
    }
    for (path, value) in gates {
        positive_u64(path, "context.rewind_gate.positive", value, out);
    }
    for (i, op) in context.edit.iter().enumerate() {
        if op.count() == 0 {
            out.push(violation(
                format!("context.edit[{i}]"),
                "context.edit.count",
                "an edit consumes at least one original unit",
            ));
        }
    }
}

/// What a block source names. The parts are checked while parsing.
enum SourceRef {
    Feed(u64),
    Program,
    Sql,
    Receipts,
    /// The payload of the signal that woke this round.
    Signal,
}

fn ident(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `feed:<u64>`, `program:<u64>.<name>`, `sql:<name>`, `receipts` or `signal`.
fn parse_source(text: &str) -> Option<SourceRef> {
    if text == "receipts" {
        return Some(SourceRef::Receipts);
    }
    if text == "signal" {
        return Some(SourceRef::Signal);
    }
    let (prefix, rest) = text.split_once(':')?;
    match prefix {
        "feed" => rest.parse::<u64>().ok().map(SourceRef::Feed),
        "program" => {
            let (id, name) = rest.split_once('.')?;
            id.parse::<u64>().ok()?;
            ident(name).then_some(SourceRef::Program)
        }
        "sql" => ident(rest).then_some(SourceRef::Sql),
        _ => None,
    }
}

fn block(
    block: &BlockSpec,
    index: usize,
    feed_ids: &BTreeSet<u32>,
    source_kind: SourceKind,
    out: &mut Vec<Violation>,
) {
    let sourced = block.needs_source();
    if let Err(message) = block.min_media_items() {
        out.push(violation(
            format!("input.blocks[{index}].params.min_media_items"),
            "input.blocks.params.min_media_items",
            message,
        ));
    }
    match &block.source {
        None if sourced => out.push(violation(
            format!("input.blocks[{index}].source"),
            "input.blocks.source.required",
            "this block kind needs a feed or program source",
        )),
        Some(text) if !non_blank(text) => out.push(violation(
            format!("input.blocks[{index}].source"),
            "input.blocks.source.format",
            "must be non-empty without whitespace",
        )),
        Some(_) if !sourced => out.push(violation(
            format!("input.blocks[{index}].source"),
            "input.blocks.source.not_allowed",
            "this block kind is supplied by the harness or by the configuration",
        )),
        _ => {}
    }
    // Referential integrity: the source must have the syntax its block kind
    // takes, and a feed reference must exist in this Trigger's capture feeds.
    if let Some(text) = &block.source
        && sourced
        && non_blank(text)
    {
        let source_path = || format!("input.blocks[{index}].source");
        match parse_source(text) {
            None => out.push(violation(
                source_path(),
                "input.blocks.source.syntax",
                "expected feed:<id>, program:<id>.<name>, sql:<name>, receipts or signal",
            )),
            Some(reference) => {
                let kind_ok = matches!(
                    (block.kind, &reference),
                    (BlockKind::Image | BlockKind::Video, SourceRef::Feed(_))
                        | (BlockKind::Audio, SourceRef::Program)
                        | (BlockKind::Program, SourceRef::Program | SourceRef::Feed(_))
                        | (BlockKind::Sql, SourceRef::Sql)
                        | (BlockKind::Receipts, SourceRef::Receipts)
                        | (
                            BlockKind::Program | BlockKind::Sql | BlockKind::Receipts,
                            SourceRef::Signal
                        )
                );
                if !kind_ok {
                    out.push(violation(
                        source_path(),
                        "input.blocks.source.kind",
                        "this block kind does not take that kind of source",
                    ));
                } else if matches!(reference, SourceRef::Signal)
                    && !matches!(source_kind, SourceKind::Signal | SourceKind::External)
                {
                    out.push(violation(
                        source_path(),
                        "input.blocks.source.signal_source",
                        "only a Trigger woken by a signal or an external event reads the signal payload",
                    ));
                } else if let SourceRef::Feed(id) = reference
                    && !u32::try_from(id).is_ok_and(|id| feed_ids.contains(&id))
                {
                    out.push(violation(
                        source_path(),
                        "input.blocks.source.missing_feed",
                        format!("capture.feeds has no feed with id {id}"),
                    ));
                }
            }
        }
    }
    if block.kind != BlockKind::Text && !block.text.is_empty() {
        out.push(violation(
            format!("input.blocks[{index}].text"),
            "input.blocks.text.text_only",
            "only a text block carries text",
        ));
    }
    if block.preroll_ms > 10_000 {
        out.push(violation(
            format!("input.blocks[{index}].preroll_ms"),
            "input.blocks.preroll_ms.range",
            "at most 10000 ms",
        ));
    }
    if block.max_age_ms == Some(0) {
        positive_u64(
            &format!("input.blocks[{index}].max_age_ms"),
            "input.blocks.max_age_ms.positive",
            block.max_age_ms,
            out,
        );
    }
    if !sourced {
        if block.preroll_ms > 0 {
            out.push(violation(
                format!("input.blocks[{index}].preroll_ms"),
                "input.blocks.preroll_ms.needs_source",
                "only a sourced block can be prepared ahead of the trigger",
            ));
        }
        if block.sample_at != SampleAt::Latest {
            out.push(violation(
                format!("input.blocks[{index}].sample_at"),
                "input.blocks.sample_at.needs_source",
                "only a sourced block declares a sampling time",
            ));
        }
        if block.max_age_ms.is_some() {
            out.push(violation(
                format!("input.blocks[{index}].max_age_ms"),
                "input.blocks.max_age_ms.needs_source",
                "only a sourced block has an age",
            ));
        }
    }
}

struct FeedRefs {
    first: usize,
    rest: Vec<usize>,
}

impl FeedRefs {
    fn new(first: usize) -> Self {
        Self {
            first,
            rest: Vec::new(),
        }
    }

    fn push(&mut self, index: usize) {
        self.rest.push(index);
    }

    fn positions(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.first).chain(self.rest.iter().copied())
    }
}

fn input(
    input: &Input,
    capture: &Capture,
    source_kind: SourceKind,
    out: &mut Vec<Violation>,
) {
    let feed_ids: BTreeSet<u32> = capture.feeds.iter().map(|feed| feed.id).collect();
    for (i, spec) in input.blocks.iter().enumerate() {
        block(spec, i, &feed_ids, source_kind, out);
        // `sample_at` selects when a captured image/video feed is sampled.
        // Sourced blocks of the other kinds are produced or read from current
        // state at request time; the contract accepts the field there (an
        // existing regression asserts a program block with preroll_ms and
        // sample_at=event validates), so it is not refused here: the host
        // only honours it for image/video feed blocks. That remaining gap is
        // recorded in the delivery note. `history` needs a historical window:
        // a latest window describes no time range to sample.
        if spec.sample_at == SampleAt::History
            && matches!(spec.kind, BlockKind::Image | BlockKind::Video)
        {
            let feed = spec
                .source
                .as_deref()
                .and_then(|source| source.strip_prefix("feed:"))
                .and_then(|id| id.parse::<u32>().ok())
                .and_then(|id| capture.feeds.iter().find(|feed| feed.id == id));
            if feed.is_some_and(|feed| feed.window.latest.is_some()) {
                out.push(violation(
                    format!("input.blocks[{i}].sample_at"),
                    "input.blocks.sample_at.history_window",
                    "sample_at=history needs a historical capture window (range_ms, at_ms or preroll_ms); a latest window gives no history range",
                ));
            }
        }
    }
    // One capture feed is sampled once per round. Two enabled image/video
    // blocks that refer to the same `feed:<id>` with different `sample_at`
    // values cannot both be honoured: refuse the ambiguity at configuration
    // time instead of silently letting the first declaration win. Blocks
    // that agree on the value, and disabled blocks, are fine.
    let mut by_feed: std::collections::BTreeMap<u32, FeedRefs> = std::collections::BTreeMap::new();
    for (i, spec) in input.blocks.iter().enumerate() {
        if !spec.enabled || !matches!(spec.kind, BlockKind::Image | BlockKind::Video) {
            continue;
        }
        let Some(id) = spec
            .source
            .as_deref()
            .and_then(|source| source.strip_prefix("feed:"))
            .and_then(|id| id.parse::<u32>().ok())
            .filter(|id| feed_ids.contains(id))
        else {
            continue;
        };
        by_feed
            .entry(id)
            .and_modify(|refs| refs.push(i))
            .or_insert_with(|| FeedRefs::new(i));
    }
    for (id, refs) in &by_feed {
        if refs.rest.is_empty() {
            continue;
        }
        // One capture feed is bound to one modality per round. An enabled
        // image block and an enabled video block that name the same feed cannot
        // both be honoured by the one capture sample: refuse the ambiguity at
        // configuration time (all conflicting blocks are named). Several blocks
        // of the same kind may still share the feed.
        let has_image = refs
            .positions()
            .any(|i| input.blocks[i].kind == BlockKind::Image);
        let has_video = refs
            .positions()
            .any(|i| input.blocks[i].kind == BlockKind::Video);
        if has_image && has_video {
            for i in refs.positions() {
                out.push(violation(
                    format!("input.blocks[{i}].kind"),
                    "input.blocks.kind.conflict",
                    format!(
                        "capture feed {id} is referenced by both image and video input blocks; enabled references to one feed must all have the same kind"
                    ),
                ));
            }
        }
        let first = input.blocks[refs.first].sample_at;
        if refs
            .rest
            .iter()
            .any(|&i| input.blocks[i].sample_at != first)
        {
            for i in refs.positions() {
                out.push(violation(
                    format!("input.blocks[{i}].sample_at"),
                    "input.blocks.sample_at.conflict",
                    format!(
                        "capture feed {id} is referenced by several input blocks with different sample_at values; one feed can be sampled at one instant per round"
                    ),
                ));
            }
        }
    }
    names("input.tools.tail", "input.tools.tail.format", &input.tools.tail, out);
}

fn capture(capture: &Capture, out: &mut Vec<Violation>) {
    let mut ids = BTreeSet::new();
    for (i, feed) in capture.feeds.iter().enumerate() {
        if !ids.insert(feed.id) {
            out.push(violation(
                format!("capture.feeds[{i}].id"),
                "capture.feeds.id.unique",
                format!("duplicate feed id {}", feed.id),
            ));
        }
        if let Some(roi) = &feed.roi {
            if roi.w == 0 || roi.h == 0 {
                out.push(violation(
                    format!("capture.feeds[{i}].roi"),
                    "capture.feeds.roi.size",
                    "width and height must be at least 1",
                ));
            }
            for (axis, origin, size) in [("x", i64::from(roi.x), roi.w), ("y", i64::from(roi.y), roi.h)] {
                if origin + i64::from(size.saturating_sub(1)) > i64::from(i32::MAX) {
                    out.push(violation(
                        format!("capture.feeds[{i}].roi.{axis}"),
                        "capture.feeds.roi.overflow",
                        "the rectangle leaves the 32 bit pixel space",
                    ));
                }
            }
        }
        let window = &feed.window;
        let modes = [
            ("latest", window.latest.is_some()),
            ("at_ms", window.at_ms.is_some()),
            ("range_ms", window.range_ms.is_some()),
            ("preroll_ms", window.preroll_ms.is_some()),
        ];
        match modes.iter().filter(|(_, on)| *on).count() {
            1 => {}
            0 => out.push(violation(
                format!("capture.feeds[{i}].window"),
                "capture.feeds.window.mode",
                "exactly one of latest, at_ms, range_ms and preroll_ms must be set",
            )),
            _ => out.push(violation(
                format!("capture.feeds[{i}].window"),
                "capture.feeds.window.mode",
                "latest, at_ms, range_ms and preroll_ms are mutually exclusive",
            )),
        }
        if let Some(latest) = &window.latest {
            if !(1..=8).contains(&latest.count) {
                out.push(violation(
                    format!("capture.feeds[{i}].window.latest.count"),
                    "capture.feeds.window.latest.count",
                    "between 1 and 8 frames",
                ));
            }
            if latest.max_age_ms == 0 {
                out.push(violation(
                    format!("capture.feeds[{i}].window.latest.max_age_ms"),
                    "capture.feeds.window.latest.max_age_ms.positive",
                    "must be at least 1",
                ));
            }
        }
        if let Some([a, b]) = window.range_ms
            && a >= b
        {
            out.push(violation(
                format!("capture.feeds[{i}].window.range_ms"),
                "capture.feeds.window.range_ms.order",
                "the range needs a < b",
            ));
        }
        if window.preroll_ms == Some(0) {
            positive_u64(
                &format!("capture.feeds[{i}].window.preroll_ms"),
                "capture.feeds.window.preroll_ms.positive",
                window.preroll_ms,
                out,
            );
        }
        let sampled = window.range_ms.is_some() || window.preroll_ms.is_some();
        match window.fps {
            Some(fps) if !(0.1..=120.0).contains(&fps) => out.push(violation(
                format!("capture.feeds[{i}].window.fps"),
                "capture.feeds.window.fps.range",
                "between 0.1 and 120",
            )),
            Some(_) if !sampled => out.push(violation(
                format!("capture.feeds[{i}].window.fps"),
                "capture.feeds.window.fps.mode",
                "only range_ms and preroll_ms windows sample at a frame rate",
            )),
            None if sampled => out.push(violation(
                format!("capture.feeds[{i}].window.fps"),
                "capture.feeds.window.fps.mode",
                "range_ms and preroll_ms windows need a frame rate",
            )),
            _ => {}
        }
        if feed.formats.is_empty() {
            out.push(violation(
                format!("capture.feeds[{i}].formats"),
                "capture.feeds.formats.non_empty",
                "a feed needs at least one format",
            ));
        }
        let mut seen = BTreeSet::new();
        for (j, format) in feed.formats.iter().enumerate() {
            if !ENCODINGS.contains(&format.as_str()) {
                out.push(violation(
                    format!("capture.feeds[{i}].formats[{j}]"),
                    "capture.feeds.formats.unknown",
                    format!("unknown encoding `{format}`"),
                ));
            }
            if !seen.insert(format.as_str()) {
                out.push(violation(
                    format!("capture.feeds[{i}].formats[{j}]"),
                    "capture.feeds.formats.unique",
                    format!("duplicate encoding `{format}`"),
                ));
            }
        }
        if !(20..=100).contains(&feed.quality) {
            out.push(violation(
                format!("capture.feeds[{i}].quality"),
                "capture.feeds.quality.range",
                "between 20 and 100",
            ));
        }
        if feed.max_frames == 0 {
            out.push(violation(
                format!("capture.feeds[{i}].max_frames"),
                "capture.feeds.max_frames.positive",
                "must be at least 1",
            ));
        }
        if feed.max_bytes == 0 {
            out.push(violation(
                format!("capture.feeds[{i}].max_bytes"),
                "capture.feeds.max_bytes.positive",
                "must be at least 1",
            ));
        }
    }
    positive_u32(
        "capture.budget.max_images",
        "capture.budget.max_images.positive",
        capture.budget.max_images,
        out,
    );
    positive_u64(
        "capture.budget.max_bytes",
        "capture.budget.max_bytes.positive",
        capture.budget.max_bytes,
        out,
    );
    positive_u32(
        "capture.budget.max_tokens",
        "capture.budget.max_tokens.positive",
        capture.budget.max_tokens,
        out,
    );
}

fn output(output: &Output, out: &mut Vec<Violation>) {
    names("output.actions", "output.actions.format", &output.actions, out);
    names("output.macros", "output.macros.format", &output.macros, out);
    let mut seen = BTreeSet::new();
    for (i, verb) in output.lifecycle.iter().enumerate() {
        if !LIFECYCLE_VERBS.contains(&verb.as_str()) {
            out.push(violation(
                format!("output.lifecycle[{i}]"),
                "output.lifecycle.known",
                format!("unknown lifecycle verb `{verb}`"),
            ));
        }
        if !seen.insert(verb.as_str()) {
            out.push(violation(
                format!("output.lifecycle[{i}]"),
                "output.lifecycle.unique",
                format!("duplicate lifecycle verb `{verb}`"),
            ));
        }
    }
    if output.max_actions == 0 {
        out.push(violation(
            "output.max_actions",
            "output.max_actions.positive",
            "must be at least 1",
        ));
    }
}

fn view(view: &View, out: &mut Vec<Violation>) {
    let mut seen = BTreeSet::new();
    for (i, mode) in view.modes.iter().enumerate() {
        if !VIEW_MODES.contains(&mode.as_str()) {
            out.push(violation(
                format!("view.modes[{i}]"),
                "view.modes.known",
                format!("unknown view mode `{mode}`"),
            ));
        }
        if !seen.insert(mode.as_str()) {
            out.push(violation(
                format!("view.modes[{i}]"),
                "view.modes.unique",
                format!("duplicate view mode `{mode}`"),
            ));
        }
    }
    if view.modes.len() > VIEW_MODES.len() {
        out.push(violation(
            "view.modes",
            "view.modes.too_many",
            format!("at most {} view modes", VIEW_MODES.len()),
        ));
    }
    if !view.max_fps.is_finite() || !(0.1..=VIEW_MAX_FPS_LIMIT).contains(&view.max_fps) {
        out.push(violation(
            "view.max_fps",
            "view.max_fps.range",
            "between 0.1 and 120",
        ));
    }
    if !(1..=VIEW_MAX_WINDOW_MS_LIMIT).contains(&view.max_window_ms) {
        out.push(violation(
            "view.max_window_ms",
            "view.max_window_ms.range",
            "between 1 and 10000",
        ));
    }
    if !(1..=VIEW_MAX_TTL_MS_LIMIT).contains(&view.max_ttl_ms) {
        out.push(violation(
            "view.max_ttl_ms",
            "view.max_ttl_ms.range",
            "between 1 and 60000",
        ));
    }
    if !(1..=VIEW_MAX_TTL_TURNS_LIMIT).contains(&view.max_ttl_turns) {
        out.push(violation(
            "view.max_ttl_turns",
            "view.max_ttl_turns.range",
            "between 1 and 8",
        ));
    }
    if !(1..=VIEW_MAX_PURE_ROUNDS_LIMIT).contains(&view.max_pure_rounds) {
        out.push(violation(
            "view.max_pure_rounds",
            "view.max_pure_rounds.range",
            "between 1 and 8",
        ));
    }
}

fn guard_params_ok(kind: super::config::GuardKind, params: &serde_json::Map<String, Value>) -> bool {
    if params.is_empty() {
        return false;
    }
    match kind {
        super::config::GuardKind::Builtin => params.iter().all(|(key, value)| {
            BUILTIN_GUARDS.iter().any(|(name, expected)| {
                *key == *name
                    && match *expected {
                        "true" => value == &Value::Bool(true),
                        text => value.as_str() == Some(text),
                    }
            })
        }),
        super::config::GuardKind::Program => {
            params.len() == 1
                && params
                    .get("program")
                    .and_then(Value::as_str)
                    .is_some_and(program_ref_ok)
        }
    }
}

/// `*` for every entry, or the name of a Kernel Program action entry.
fn entry_ok(entry: &str) -> bool {
    entry == "*" || crate::entries::Builtin::ALL.iter().any(|b| b.name() == entry)
}

fn validity(validity: &Validity, out: &mut Vec<Violation>) {
    positive_u64(
        "validity.max_age_ms",
        "validity.max_age_ms.positive",
        validity.max_age_ms,
        out,
    );
    let mut seen: BTreeSet<(&'static str, &str, String)> = BTreeSet::new();
    for (i, guard) in validity.guards.iter().enumerate() {
        if !entry_ok(&guard.entry) {
            out.push(violation(
                format!("validity.guards[{i}].entry"),
                "validity.guards.entry",
                "expected `*` or a Kernel Program action entry name",
            ));
        }
        if !guard_params_ok(guard.kind, &guard.params) {
            out.push(violation(
                format!("validity.guards[{i}].params"),
                "validity.guards.params",
                "builtin guards take foreground_window=\"unchanged\" or target_visible=true; a program guard takes program=\"<program>.<function>\"",
            ));
        }
        if guard.kind == GuardKind::Program
            && let Some(program) = guard.params.get("program").and_then(Value::as_str)
            && program.len() > MAX_NAME
        {
            out.push(violation(
                format!("validity.guards[{i}].params.program"),
                "name.too_long",
                format!("at most {MAX_NAME} bytes"),
            ));
        }
        // Params are an ordered map, so their JSON text is a stable key.
        let key = (
            guard.kind.as_str(),
            guard.entry.as_str(),
            serde_json::to_string(&guard.params).unwrap_or_default(),
        );
        if !seen.insert(key) {
            out.push(violation(
                format!("validity.guards[{i}]"),
                "validity.guards.unique",
                "duplicate guard",
            ));
        }
    }
}

fn visit_json_leaves(prefix: &FieldPath, value: &Value, visit: &mut impl FnMut(&FieldPath, &Value)) {
    match classify(prefix) {
        NodeKind::Leaf(_) => visit(prefix, value),
        NodeKind::Struct => {
            if let Some(map) = value.as_object() {
                for (key, child) in map {
                    visit_json_leaves(&prefix.join_name(key), child, visit);
                }
            }
        }
        NodeKind::StructList => {
            if let Some(items) = value.as_array() {
                for (i, item) in items.iter().enumerate() {
                    visit_json_leaves(&prefix.join_index(i as u64), item, visit);
                }
            }
        }
        NodeKind::Unknown => {}
    }
}

fn any_string_longer_than(value: &Value, limit: usize) -> bool {
    match value {
        Value::String(text) => text.len() > limit,
        Value::Array(items) => items.iter().any(|item| any_string_longer_than(item, limit)),
        Value::Object(map) => map.values().any(|item| any_string_longer_than(item, limit)),
        _ => false,
    }
}

/// Array, name and text bounds that hold for every leaf, whatever the
/// section. They keep a model-supplied configuration bounded.
fn bounds(config: &TriggerConfig, out: &mut Vec<Violation>) {
    for (path, len) in [
        ("input.blocks", config.input.blocks.len()),
        ("capture.feeds", config.capture.feeds.len()),
        ("validity.guards", config.validity.guards.len()),
    ] {
        if let Some(cap) = list_cap(&FieldPath::parse(path).expect("registry path is canonical"))
            && len > cap
        {
            out.push(array_too_long(path, len, cap));
        }
    }
    let value = config.to_value();
    visit_json_leaves(&FieldPath::root(), &value, &mut |path, leaf| {
        let Some(spec) = lookup(path) else {
            return;
        };
        match spec.ty {
            FieldType::Str | FieldType::Object => {
                if any_string_longer_than(leaf, MAX_TEXT) {
                    out.push(violation(
                        path.to_string(),
                        "string.too_long",
                        format!("at most {MAX_TEXT} bytes per string"),
                    ));
                }
            }
            FieldType::Edits => {
                if any_string_longer_than(leaf, MAX_TEXT) {
                    out.push(violation(
                        path.to_string(),
                        "string.too_long",
                        format!("at most {MAX_TEXT} bytes per string"),
                    ));
                }
                if let Some(cap) = list_cap(path)
                    && let Some(items) = leaf.as_array()
                    && items.len() > cap
                {
                    out.push(array_too_long(&path.to_string(), items.len(), cap));
                }
            }
            FieldType::Name => {
                if leaf.as_str().is_some_and(|name| name.len() > MAX_NAME) {
                    out.push(violation(
                        path.to_string(),
                        "name.too_long",
                        format!("at most {MAX_NAME} bytes"),
                    ));
                }
            }
            FieldType::NameList => {
                let items = leaf.as_array().map(Vec::as_slice).unwrap_or(&[]);
                if let Some(cap) = list_cap(path)
                    && items.len() > cap
                {
                    out.push(violation(
                        path.to_string(),
                        "array.too_long",
                        format!("at most {cap} items, got {}", items.len()),
                    ));
                }
                let mut prefix_text: Option<String> = None;
                for (i, item) in items.iter().enumerate() {
                    if item.as_str().is_some_and(|name| name.len() > MAX_NAME) {
                        let base = prefix_text.get_or_insert_with(|| path.to_string());
                        out.push(violation(
                            format!("{base}[{i}]"),
                            "name.too_long",
                            format!("at most {MAX_NAME} bytes"),
                        ));
                    }
                }
            }
            _ => {}
        }
    });
}

/// Check a whole configuration. All violations are returned.
pub fn validate(config: &TriggerConfig) -> Result<(), Vec<Violation>> {
    let mut out = Vec::new();
    identity(&config.identity, &mut out);
    source(&config.source, &mut out);
    if let Some(change) = &config.source.frame_change {
        if !matches!(config.target.kind, TargetKind::Llm | TargetKind::Program) {
            out.push(violation(
                "source.frame_change",
                "source.frame_change.target_kind",
                "frame_change is only legal for an llm or program target; a macro target cannot execute it",
            ));
        }
        if !config.capture.feeds.iter().any(|feed| feed.id == change.feed) {
            out.push(violation(
                "source.frame_change.feed",
                "source.frame_change.feed.missing",
                format!("capture.feeds of this Trigger has no feed with id {}", change.feed),
            ));
        }
    }
    schedule(&config.schedule, &mut out);
    limits(&config.limits, &config.source, &config.target, &mut out);
    target(&config.target, &mut out);
    inference(&config.inference, &config.target, &mut out);
    if config.inference.tool_search == ToolSearch::On && !config.input.tools.core {
        out.push(violation(
            "inference.tool_search",
            "inference.tool_search.core",
            "client tool search requires input.tools.core",
        ));
    }
    context(&config.context, &mut out);
    input(&config.input, &config.capture, config.source.kind, &mut out);
    capture(&config.capture, &mut out);
    view(&config.view, &mut out);
    let reserved_view_feed_internal = crate::prompt::VIEW_FEED_ID | crate::prompt::CAPTURE_FEED_ID_OFFSET;
    for (i, feed) in config.capture.feeds.iter().enumerate() {
        // Binding maps a capture feed id to `id | CAPTURE_FEED_ID_OFFSET`. Any
        // id that lands on the reserved internal view feed id is rejected in
        // every configuration (enabled or not); 0xFFFFFFFE is the only such
        // alias of the old id space, because the high bit is already reserved
        // for capture feeds by the runtime binding check.
        if (feed.id | crate::prompt::CAPTURE_FEED_ID_OFFSET) == reserved_view_feed_internal
            && feed.id != crate::prompt::VIEW_FEED_ID
        {
            out.push(violation(
                format!("capture.feeds[{i}].id"),
                "capture.feeds.id.alias",
                "this id maps to the reserved ephemeral view feed id after CAPTURE_FEED_ID_OFFSET is applied; it is rejected regardless of view.enabled",
            ));
        }
        if config.view.enabled && feed.id == crate::prompt::VIEW_FEED_ID {
            out.push(violation(
                format!("capture.feeds[{i}].id"),
                "capture.feeds.id.reserved",
                "this id is reserved for the ephemeral view feed while view.enabled is true",
            ));
        }
    }
    output(&config.output, &mut out);
    validity(&config.validity, &mut out);
    bounds(config, &mut out);
    if out.is_empty() { Ok(()) } else { Err(out) }
}

/// Structural validation plus the one rule that needs the clock: an instance
/// whose `limits.expires_at_us` is not later than `now_us` is already expired.
pub fn validate_at(config: &TriggerConfig, now_us: u64) -> Result<(), Vec<Violation>> {
    let mut out = validate(config).err().unwrap_or_default();
    if let Some(expiry) = config.limits.expires_at_us
        && expiry <= now_us
    {
        out.push(violation(
            "limits.expires_at_us",
            "limits.expires_at_us.past",
            format!("expires at {expiry}, which is not later than now {now_us}"),
        ));
    }
    if out.is_empty() { Ok(()) } else { Err(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_cap_matches_concrete_and_wildcard_paths_without_false_positives() {
        for &(name, cap) in LIST_CAPS {
            let concrete = name.replace("[*]", "[3]");
            let parsed = FieldPath::parse(&concrete).unwrap();
            assert_eq!(list_cap(&parsed), Some(cap), "path {concrete}");
        }
        assert_eq!(list_cap(&FieldPath::parse("capture").unwrap()), None);
        assert_eq!(list_cap(&FieldPath::parse("capture.feeds[0]").unwrap()), None);
        assert_eq!(list_cap(&FieldPath::parse("capture.feeds[0].formats.extra").unwrap()), None);
    }
}
