//! Bounded, pre-redacted provenance audit index (P06/G-16).
//!
//! This is not a copy of the event bus. Raw host events may contain model
//! output, page text, SQL, tool arguments or provider errors. AuditIndex
//! keeps only an explicit structural projection: identifiers, numeric ids,
//! event/outcome enums, configuration paths (never before/after values),
//! and an error/reason category (never the free-form text). The projection
//! is built when the event is emitted, so sensitive values never become part
//! of the provenance surface.
//!
//! It is an in-process ring: bounded by audit.capacity, default 4096. Every
//! eviction increments dropped; nothing is written to disk and no lock is
//! held across I/O. The host installs its observer only when
//! audit.query_enabled is explicitly true.

use crate::obs::{ObsEvent, TriggerRef};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;

/// Default audit ring capacity. Independent from obs.bus_capacity.
pub const DEFAULT_CAPACITY: usize = 4096;
/// Hard upper bound accepted by HostConfig and by AuditIndex::new.
pub const MAX_CAPACITY: usize = 65_536;

/// One already-redacted structural event record.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditRecord {
    /// Sequence assigned by the event bus.
    pub seq: u64,
    /// Monotonic host time injected at emission.
    pub at_us: u64,
    /// Stable event kind name.
    pub kind: String,
    /// Trigger attribution as a wire-safe reference; never raw data.
    pub trigger: Option<TriggerRef>,
    /// Host round attribution.
    pub round: Option<u64>,
    /// Whitelisted, redacted fields; see module docs.
    pub data: Value,
    /// True when this event reports a failure/refusal/uncertain outcome.
    pub failure: bool,
    /// True for trigger.config_changed.
    pub config_change: bool,
}

/// Counters for the bounded audit ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditStats {
    pub capacity: usize,
    pub retained: usize,
    /// Number of events accepted by the observer.
    pub recorded: u64,
    /// Records evicted because the ring was full (or skipped at capacity zero).
    pub dropped: u64,
    pub oldest_seq: Option<u64>,
    pub latest_seq: Option<u64>,
}

/// Bounded in-process ring of redacted audit records.
#[derive(Debug)]
pub struct AuditIndex {
    capacity: usize,
    entries: VecDeque<AuditRecord>,
    recorded: u64,
    dropped: u64,
    oldest_seq: Option<u64>,
    latest_seq: Option<u64>,
}

impl AuditIndex {
    /// A ring retaining at most capacity records (clamped to 1..=MAX_CAPACITY).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, MAX_CAPACITY);
        Self {
            capacity,
            entries: VecDeque::with_capacity(capacity.min(1024)),
            recorded: 0,
            dropped: 0,
            oldest_seq: None,
            latest_seq: None,
        }
    }

    /// Project and append one event. Called synchronously from the bus
    /// observer; O(1), no I/O, no waiting.
    pub fn record(&mut self, event: &ObsEvent) {
        let record = project(event);
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.recorded = self.recorded.saturating_add(1);
        self.latest_seq = Some(event.seq);
        self.entries.push_back(record);
        self.oldest_seq = self.entries.front().map(|record| record.seq);
    }

    pub fn stats(&self) -> AuditStats {
        AuditStats {
            capacity: self.capacity,
            retained: self.entries.len(),
            recorded: self.recorded,
            dropped: self.dropped,
            oldest_seq: self.oldest_seq,
            latest_seq: self.latest_seq,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// A stable, oldest-first copy of retained records. Small (<=65536
    /// records, each bounded); never waits for an external producer.
    pub fn snapshot(&self) -> Vec<AuditRecord> {
        self.entries.iter().cloned().collect()
    }

    pub fn stats_json(&self) -> Value {
        let stats = self.stats();
        json!({
            "capacity": stats.capacity,
            "retained": stats.retained,
            "recorded": stats.recorded,
            "dropped": stats.dropped,
            "oldest_seq": stats.oldest_seq,
            "latest_seq": stats.latest_seq,
        })
    }
}

fn is_safe_number_bool_field(key: &str) -> bool {
    matches!(
        key,
        "config_version"
            | "version"
            | "count"
            | "feed"
            | "frame_id"
            | "next_due_us"
            | "root_round"
            | "parent_round"
            | "invocation"
            | "step_ticket"
            | "effect_id"
            | "wait_us"
            | "waited_ms"
            | "waited_us"
            | "deadline_us"
            | "started_us"
            | "outcome_us"
            | "device_end_us"
            | "finished_us"
            | "requested_version"
            | "numeric_id"
            | "tokens"
            | "direct"
            | "cascaded"
            | "renew"
            | "drained"
            | "uncertain"
            | "authenticated"
            // AnyMatching lifecycle projections: numeric task/member keys and counts.
            | "task_scope"
            | "task_id"
            | "member_namespace"
            | "member_object"
            | "member_generation"
            | "since_us"
            | "consumed"
            | "quarantined"
    )
}

fn is_safe_token_field(key: &str) -> bool {
    matches!(
        key,
        "action"
            | "actor"
            | "branch"
            | "function"
            | "holder"
            | "id"
            | "kind"
            | "level"
            | "op"
            | "origin"
            | "program"
            | "source"
            | "status"
            | "target"
            | "to"
            | "verb"
            | "via"
            | "from"
            // AnyMatching quarantine decision enum (consumed/released). The dedicated
            // closed quarantine-cause enum is handled separately below, never through
            // this generic safe-token copy.
            | "resolution"
            // Local operator control-plane fixed command/result vocabulary.
            | "operation"
            | "decision"
            | "result"
    )
}

/// The only allowed projections for `quarantine_reason`.
const QUARANTINE_REASONS: &[&str] = &[
    "uncertain",
    "success_without_device_success",
    "no_device_report",
    "unconfirmed",
];

/// Redact one event through the same whitelist used by the in-memory index.
/// Used by the optional durable audit journal; raw event data never leaves here.
pub fn redact_event(event: &ObsEvent) -> AuditRecord { project(event) }

fn project(event: &ObsEvent) -> AuditRecord {
    let mut safe = Map::new();
    if let Some(data) = event.data.as_object() {
        for (key, value) in data {
            if key == "reason" || key == "error" {
                if let Some(text) = value.as_str() {
                    safe.insert(key.clone(), Value::String(reason_category(text)));
                } else if !value.is_null() {
                    safe.insert(key.clone(), Value::String("other".to_owned()));
                }
                continue;
            }
            if key == "changes" {
                if let Some(paths) = config_paths(value) {
                    safe.insert("paths".to_owned(), Value::Array(paths.into_iter().map(Value::String).collect()));
                }
                continue;
            }
            if key == "stream" || key == "frame_ids" || key == "child_rounds" {
                if let Some(values) = number_array(value) {
                    safe.insert(
                        key.clone(),
                        Value::Array(values.into_iter().map(|n| Value::Number(n.into())).collect()),
                    );
                }
                continue;
            }
            if key == "outcome" {
                let text = value
                    .as_str()
                    .map(outcome_category_str)
                    .unwrap_or("other");
                safe.insert("outcome".to_owned(), Value::String(text.to_owned()));
                continue;
            }
            // Closed quarantine-cause enum, normalized at projection time as
            // well as durable readback: a forged/future raw token is omitted
            // rather than copied into a record the validator would reject.
            // Legal tokens are preserved exactly (they are part of the audit
            // contract); invalid/non-string values never reach AuditRecord data.
            if key == "quarantine_reason" {
                if let Some(text) = value.as_str()
                    && QUARANTINE_REASONS.contains(&text)
                {
                    safe.insert("quarantine_reason".to_owned(), Value::String(text.to_owned()));
                }
                continue;
            }
            if key == "path" {
                if let Some(path) = value.as_str() {
                    safe.insert("path".to_owned(), Value::String(path_component_str(path).to_owned()));
                }
                continue;
            }
            if key == "step" {
                if value.is_boolean() || value.is_u64() || value.is_i64() {
                    safe.insert(key.clone(), value.clone());
                } else if let Some(text) = value.as_str()
                    && is_safe_token(text, 96)
                {
                    safe.insert(key.clone(), Value::String(text.to_owned()));
                }
                continue;
            }
            if is_safe_number_bool_field(key) {
                if value.is_boolean() || value.is_u64() || value.is_i64() {
                    safe.insert(key.clone(), value.clone());
                }
                continue;
            }
            if is_safe_token_field(key) {
                if let Some(text) = value.as_str()
                    && is_safe_token(text, 96)
                {
                    safe.insert(key.clone(), Value::String(text.to_owned()));
                }
                continue;
            }
            // Everything else is deliberately not copied: raw model/page/tool/
            // SQL/provider text, args, values and nested before/after records.
        }
    }
    let raw_outcome = event.data.get("outcome").and_then(Value::as_str);
    let raw_status = event.data.get("status").and_then(Value::as_str);
    AuditRecord {
        seq: event.seq,
        at_us: event.at_us,
        kind: sanitize_kind(event.kind.as_str()),
        trigger: event.trigger.map(TriggerRef::from_handle),
        round: event.round,
        data: Value::Object(safe),
        failure: is_failure(event.kind.as_str(), raw_outcome, raw_status, &event.data),
        config_change: event.kind.as_str() == "trigger.config_changed",
    }
}


/// Round120 durable-journal readback revalidation: prove an already-deserialized
/// AuditRecord is still exactly one of the shapes `project` can emit. The
/// journal checksum only binds bytes, so it cannot make hand-written extra
/// fields, non-whitelisted data, wrong JSON types or inconsistent redaction
/// flags trustworthy. This validator is intentionally independent of any raw
/// ObsEvent: it checks closed output grammar (keys/types/normalization/derived
/// flags), never looks at or requires original sensitive input.
pub(crate) fn validate_redacted_record(record: &AuditRecord) -> Result<(), String> {
    // sanitize_kind keeps a safe ASCII token <=64 bytes or maps to "other".
    if record.kind != "other" && !is_safe_token(&record.kind, 64) {
        return Err(format!("record.kind is not a sanitized safe token or 'other': {:?}", record.kind));
    }
    if record.config_change != (record.kind == "trigger.config_changed") {
        return Err(format!("record.config_change must equal kind==trigger.config_changed (got {} for {:?})", record.config_change, record.kind));
    }
    let data = record.data.as_object().ok_or_else(|| "record.data must be a whitelist object, not scalar/array/null".to_owned())?;
    for (key, value) in data {
        let bad = |what: &str| format!("record.data[{key:?}] {what}");
        match key.as_str() {
            // Raw reason/error text is irreversibly reduced to a closed category;
            // null/absent raw key produces no field, every retained field is string.
            "reason" | "error" => {
                let text = value.as_str().ok_or_else(|| bad("must be a category string"))?;
                if !is_reason_category(text) {
                    return Err(bad("is not a member of the closed reason_category output set (arbitrary/raw text forbidden)"));
                }
            }
            // Raw `changes` is transformed into only the sanitized `paths` list.
            "paths" => {
                let paths = value.as_array().ok_or_else(|| bad("must be an array of sanitized path strings"))?;
                if paths.len() > 64 { return Err(bad("has more than 64 paths")); }
                for path in paths {
                    let text = path.as_str().ok_or_else(|| bad("path item must be a string"))?;
                    if path_component_str(text) != text {
                        return Err(bad("path item is not path_component-normalized (raw/out-of-charset or oversize path)"));
                    }
                }
            }
            "stream" | "frame_ids" | "child_rounds" => {
                let values = value.as_array().ok_or_else(|| bad("must be an array of u64"))?;
                if values.len() > 64 { return Err(bad("has more than 64 numbers")); }
                if values.iter().any(|item| item.as_u64().is_none()) {
                    return Err(bad("contains a non-u64 item (negative/float/string/object forbidden)"));
                }
            }
            // Leading identifier only <=32 ASCII alphanumeric/underscore, or other.
            "outcome" => {
                let text = value.as_str().ok_or_else(|| bad("must be an outcome_category string"))?;
                if outcome_category_str(text) != text {
                    return Err(bad("is not an outcome_category-normalized leading identifier (raw/arbitrary text forbidden)"));
                }
            }
            // Dedicated quarantine-cause enum: unlike generic free-text `reason`,
            // this field preserves the exact closed token and legal boundary
            // (success_without_device_success is 30 bytes, below the 96 cap).
            "quarantine_reason" => {
                let text = value.as_str().ok_or_else(|| bad("must be a quarantine reason token"))?;
                if !QUARANTINE_REASONS.contains(&text) {
                    return Err(bad("is not one of the closed quarantine reason tokens"));
                }
            }
            // Only sanitized path_component strings are retained; arbitrary strings/
            // objects/numbers under raw `path` are dropped by the projection.
            "path" => {
                let text = value.as_str().ok_or_else(|| bad("must be a sanitized path string"))?;
                if path_component_str(text) != text {
                    return Err(bad("is not path_component-normalized (raw/out-of-charset or oversize path forbidden)"));
                }
            }
            "step" => {
                let valid_scalar = value.is_boolean() || value.is_i64() || value.is_u64();
                let valid_token = value.as_str().is_some_and(|text| is_safe_token(text, 96));
                if !valid_scalar && !valid_token {
                    return Err(bad("must be a safe ASCII token, boolean or integer (raw/oversize/out-of-charset text, float, null or container forbidden)"));
                }
            }
            _ if is_safe_number_bool_field(key) => {
                if !(value.is_boolean() || value.is_i64() || value.is_u64()) {
                    return Err(bad("must be a JSON boolean or integer (float/null/string/container forbidden)"));
                }
            }
            _ if is_safe_token_field(key) => {
                let text = value.as_str().ok_or_else(|| bad("must be a sanitized ASCII token string"))?;
                if !is_safe_token(text, 96) {
                    return Err(bad("is not a safe_token-normalized token (raw/oversize/out-of-charset text forbidden)"));
                }
            }
            _ => return Err(format!("record.data key {key:?} is not in the AuditIndex projection whitelist")),
        }
    }
    // Derived redaction classifications must agree with the projected fields.
    // These are exactly `is_failure` reconstructed from normalized output: the
    // only raw values it inspects are unsafe-token/boolean/numeric inputs which
    // project either copies losslessly (true/status/outcome category) or omits
    // such that they cannot make the original failure true.
    let outcome = data.get("outcome").and_then(Value::as_str);
    let status = data.get("status").and_then(Value::as_str);
    let failed_outcome = || outcome.is_some_and(|s| s.starts_with("Failed") || s.starts_with("Cancelled") || s.starts_with("Aborted"));
    let expected_failure = match record.kind.as_str() {
        "round.aborted" | "effect.rejected" | "effect.uncertain" | "admission.denied"
        | "program.cancelled" | "estop" | "input.release_failed" | "macro.refused"
        | "intent.refused" | "tool.receipt_unsettled" | "tool.quarantined" | "context.edit.refused" | "budget.refused"
        | "operator.refused" => true,
        "macro.finished" => data.get("uncertain").and_then(Value::as_bool) == Some(true) || failed_outcome(),
        "program.finished" => matches!(status, Some("failed" | "cancelled" | "Failed" | "Cancelled" | "ConditionFailed")),
        "round.finished" => failed_outcome(),
        _ => false,
    };
    if record.failure != expected_failure {
        return Err(format!("record.failure={} is inconsistent with kind/data projection (expected {expected_failure})", record.failure));
    }
    Ok(())
}

fn sanitize_kind(kind: &str) -> String {
    if is_safe_token(kind, 64) {
        kind.to_owned()
    } else {
        "other".to_owned()
    }
}

/// Keep only configured field paths; before/after values are never looked at.
fn config_paths(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    let mut paths = Vec::new();
    for item in items.iter().take(64) {
        if let Some(path) = item.get("path").and_then(Value::as_str) {
            paths.push(path_component_str(path).to_owned());
        }
    }
    Some(paths)
}

fn path_component_str(path: &str) -> &str {
    if path.is_empty() || path.len() > 160 {
        return "other";
    }
    if path.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'-' | b'.' | b'[' | b']' | b'*' | b':' | b'@' | b'/' | b',')
    }) {
        path
    } else {
        "other"
    }
}

fn is_safe_token(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'
                )
        })
}

fn number_array(value: &Value) -> Option<Vec<u64>> {
    let items = value.as_array()?;
    if items.len() > 64 {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(item.as_u64()?);
    }
    Some(out)
}

/// Stable keyword -> closed category label table shared by projection and
/// readback membership validation. Outputs include underscore labels.
const REASON_TABLE: &[(&str, &str)] = &[
    ("not authorized", "permission"),
    ("unauthorized", "permission"),
    ("permission", "permission"),
    ("forbidden", "permission"),
    ("protected", "protected"),
    ("approval", "approval"),
    ("not offered", "not_offered"),
    ("withdraw", "withdrawn"),
    ("revoked", "revoked"),
    ("emergency stop", "estop"),
    ("estop", "estop"),
    ("cancelled", "cancelled"),
    ("canceled", "cancelled"),
    ("cancel", "cancelled"),
    ("timed out", "timeout"),
    ("timeout", "timeout"),
    ("deadline", "timeout"),
    ("clock", "clock"),
    ("stale", "stale"),
    ("not yet visible", "not_visible"),
    ("not wired", "not_wired"),
    ("no archive", "no_archive"),
    ("no context archive", "no_archive"),
    ("admission", "admission"),
    ("quota", "quota"),
    ("rate limit", "quota"),
    ("budget", "budget"),
    ("limit", "limit"),
    ("exhaust", "limit"),
    ("expired", "expired"),
    ("expiry", "expired"),
    ("not found", "not_found"),
    ("unknown", "unknown"),
    ("missing", "missing"),
    ("malformed", "malformed"),
    ("invalid", "invalid"),
    ("unsupported", "unsupported"),
    ("not implemented", "unsupported"),
    ("unavailable", "unavailable"),
    ("unreachable", "unavailable"),
    ("connection", "transport"),
    ("transport", "transport"),
    ("provider", "provider"),
    ("http", "transport"),
    ("disconnect", "transport"),
    ("stream", "transport"),
    ("assembly", "assembly"),
    ("scene", "scene"),
    ("conflict", "conflict"),
    ("closed", "closed"),
    ("stalled", "timeout"),
    ("refused", "refused"),
    ("rejected", "rejected"),
    ("failure", "failed"),
    ("failed", "failed"),
    ("error", "error"),
];

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, tail)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w[0].eq_ignore_ascii_case(&first) && w[1..].eq_ignore_ascii_case(tail))
}

fn reason_category_str(raw: &str) -> &'static str {
    let raw_bytes = raw.as_bytes();
    for (needle, category) in REASON_TABLE {
        if contains_ascii_ignore_case(raw_bytes, needle.as_bytes()) {
            return category;
        }
    }
    "other"
}

/// Closed error/reason category. Raw free text (which may include model output,
/// page text, tool/SQL fragments, URLs or credentials) is never returned.
/// Matching uses only stable keywords and returns a fixed label from REASON_TABLE.
pub fn reason_category(raw: &str) -> String {
    reason_category_str(raw).to_owned()
}


/// Membership in the exact closed set of `reason_category` outputs: every
/// category label in `REASON_TABLE` plus `other`. Do NOT feed a stored label
/// back through `reason_category`: raw phrases such as `not offered` produce
/// underscore labels (`not_offered`) which are valid outputs but are not
/// themselves raw needles (reclassification would incorrectly return other).
pub(crate) fn is_reason_category(text: &str) -> bool {
    matches!(
        text,
        "other"
            | "permission"
            | "protected"
            | "approval"
            | "not_offered"
            | "withdrawn"
            | "revoked"
            | "estop"
            | "cancelled"
            | "timeout"
            | "clock"
            | "stale"
            | "not_visible"
            | "not_wired"
            | "no_archive"
            | "admission"
            | "quota"
            | "budget"
            | "limit"
            | "expired"
            | "not_found"
            | "unknown"
            | "missing"
            | "malformed"
            | "invalid"
            | "unsupported"
            | "unavailable"
            | "transport"
            | "provider"
            | "assembly"
            | "scene"
            | "conflict"
            | "closed"
            | "refused"
            | "rejected"
            | "failed"
            | "error"
    )
}

fn outcome_category_str(raw: &str) -> &str {
    let end = raw
        .as_bytes()
        .iter()
        .take(32)
        .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_')
        .count();
    if end == 0 { "other" } else { &raw[..end] }
}

/// Keep only the leading result-enum identifier (Failed(Timeout) -> Failed,
/// Done(...) -> Done, Committed -> Committed). Details are never copied.
pub fn outcome_category(raw: &str) -> String {
    outcome_category_str(raw).to_owned()
}

fn is_failure(kind: &str, outcome: Option<&str>, status: Option<&str>, raw: &Value) -> bool {
    match kind {
        "round.aborted"
        | "effect.rejected"
        | "effect.uncertain"
        | "admission.denied"
        | "program.cancelled"
        | "estop"
        | "input.release_failed"
        | "macro.refused"
        | "intent.refused"
        | "tool.receipt_unsettled"
        | "tool.quarantined"
        | "context.edit.refused"
        | "budget.refused"
        | "operator.refused" => true,
        "macro.finished" => {
            raw.get("uncertain").and_then(Value::as_bool) == Some(true)
                || outcome.is_some_and(|text| {
                    text.starts_with("Failed")
                        || text.starts_with("Cancelled")
                        || text.starts_with("Aborted")
                })
        }
        "program.finished" => status.is_some_and(|text| {
            matches!(
                text,
                "failed" | "cancelled" | "Failed" | "Cancelled" | "ConditionFailed"
            )
        }),
        "round.finished" => outcome.is_some_and(|text| {
            text.starts_with("Failed")
                || text.starts_with("Cancelled")
                || text.starts_with("Aborted")
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::EventKind;

    fn event(kind: EventKind, data: Value) -> ObsEvent {
        ObsEvent::new(1_000, kind).with_data(data)
    }

    #[test]
    fn raw_sensitive_text_never_enters_the_projection() {
        let canary = "CANARY_SECRET_PAGE_TEXT_9f3d";
        let key = concat!("sk-", "CANARY-SECRET-KEY-123456");
        let event = event(
            EventKind::TriggerConfigChanged,
            json!({
                "version": 7,
                "actor": "T1",
                "changes": [{"path": "source.period_ms", "before": canary, "after": key}],
                "reason": format!("provider failed with {key} and {canary}"),
                "error": key,
                "tool_args": {"text": canary},
                "raw_output": canary,
            }),
        );
        let record = project(&event);
        let encoded = serde_json::to_string(&record).unwrap();
        assert!(!encoded.contains(canary), "{encoded}");
        assert!(!encoded.contains(key), "{encoded}");
        assert_eq!(record.data["paths"], json!(["source.period_ms"]));
        assert_eq!(record.data["reason"], json!("provider"));
        assert_eq!(record.data["error"], json!("other"));
        assert!(record.config_change);
        assert!(record.data.get("tool_args").is_none());
    }

    #[test]
    fn outcome_and_reason_are_closed_categories() {
        assert_eq!(outcome_category("Failed(Timeout)"), "Failed");
        assert_eq!(outcome_category("Done({text: secret})"), "Done");
        assert_eq!(outcome_category("CANARY secret with spaces"), "CANARY");
        assert_eq!(outcome_category("!non_ident"), "other");
        assert_eq!(outcome_category(&"A".repeat(40)), "A".repeat(32));
        assert_eq!(reason_category("stale edit: CANARY"), "stale");
        assert_eq!(reason_category("Request TIMED OUT mid-turn"), "timeout");
        assert_eq!(reason_category("HTTP 502 from gateway"), "transport");
        assert_eq!(reason_category("CANARY w/ spaces"), "other");
        assert!(is_reason_category("other"));
        for (_, category) in REASON_TABLE {
            assert!(is_reason_category(category), "missing category {category}");
        }
    }

    #[test]
    fn macro_failure_keeps_attribution_but_never_payload_or_detail() {
        let canary = "CANARY_MACRO_RESULT_PAYLOAD_71ac";
        let event = event(
            crate::obs::EventKind::Other("macro.finished".to_owned()),
            json!({
                "invocation": 9,
                "id": "click_t2",
                "version": 3,
                "kind": "program",
                "value": {"text": canary},
                "outcome": "Failed(Timeout)",
                "direct": false,
                "origin": "macro",
                "root_round": 11,
                "parent_round": 14,
                "started_us": 100,
                "outcome_us": 200,
                "device_end_us": 250,
                "finished_us": 260,
                "drained": true,
                "steps": [{"id": "secret-step", "reason": canary}],
                "reason": format!("timeout while reading {canary}"),
                "uncertain": false,
                "caller_round": 14,
            }),
        );
        let record = project(&event);
        assert!(record.failure);
        assert_eq!(record.data["outcome"], "Failed");
        assert_eq!(record.data["invocation"], 9);
        assert_eq!(record.data["root_round"], 11);
        assert_eq!(record.data["parent_round"], 14);
        assert_eq!(record.data["origin"], "macro");
        assert_eq!(record.data["id"], "click_t2");
        assert_eq!(record.data["reason"], "timeout");
        assert_eq!(record.data["version"], 3);
        assert!(record.data.get("value").is_none());
        assert!(record.data.get("steps").is_none());
        let text = serde_json::to_string(&record).unwrap();
        assert!(
            !text.contains(canary) && !text.contains("secret-step"),
            "{text}"
        );
    }

    #[test]
    fn macro_step_keeps_safe_token_and_ticket_while_preserving_legacy_scalar() {
        let valid = project(&event(
            crate::obs::EventKind::EffectQueued,
            json!({
                "effect_id": 1,
                "op": "click",
                "origin": "macro_step",
                "root_round": 3,
                "parent_round": 4,
                "invocation": 7,
                "step": "click_ok",
                "step_ticket": 42,
                "stream": [2, 5],
            }),
        ));
        assert_eq!(valid.data["step"], "click_ok");
        assert_eq!(valid.data["step_ticket"], 42);
        assert!(validate_redacted_record(&valid).is_ok());

        let unsafe_step = project(&event(
            crate::obs::EventKind::EffectQueued,
            json!({
                "effect_id": 2,
                "op": "click",
                "invocation": 7,
                "step": "raw page text with spaces",
                "step_ticket": 43,
            }),
        ));
        assert!(unsafe_step.data.get("step").is_none());
        assert_eq!(unsafe_step.data["step_ticket"], 43);
        assert!(validate_redacted_record(&unsafe_step).is_ok());

        let mut forged = valid.clone();
        forged.data["step"] = json!("raw page text with spaces");
        assert!(validate_redacted_record(&forged).is_err());
        forged.data["step"] = json!(1.5);
        assert!(validate_redacted_record(&forged).is_err());

        let mut legacy = valid;
        legacy.data["step"] = json!(3);
        assert!(validate_redacted_record(&legacy).is_ok());
    }

    #[test]
    fn anymatching_quarantine_reason_and_failure_survive_audit_projection() {
        for reason in [
            "uncertain",
            "success_without_device_success",
            "no_device_report",
            "unconfirmed",
        ] {
            let quarantined = event(
                EventKind::Other("tool.quarantined".to_owned()),
                json!({
                    "task_scope": 7u64,
                    "task_id": 99u64,
                    "member_namespace": 1u64,
                    "member_object": 42u64,
                    "member_generation": 3u64,
                    "quarantine_reason": reason,
                    "since_us": 1234u64,
                }),
            );
            let record = project(&quarantined);
            assert!(record.failure, "quarantine is an uncertain outcome: {reason}");
            assert_eq!(record.data["quarantine_reason"], json!(reason));
            assert!(
                record.data.get("reason").is_none(),
                "the dedicated cause is not re-routed through generic reason: {record:?}"
            );
            assert_eq!(record.data["task_scope"], json!(7));
            assert_eq!(record.data["member_object"], json!(42));
            assert_eq!(record.data["since_us"], json!(1234));
            assert_eq!(validate_redacted_record(&record), Ok(()));

            let resolved = event(
                EventKind::Other("tool.quarantine_resolved".to_owned()),
                json!({
                    "actor": "operator-a",
                    "task_scope": 7u64,
                    "task_id": 99u64,
                    "member_namespace": 1u64,
                    "member_object": 42u64,
                    "member_generation": 3u64,
                    "resolution": "released",
                    "quarantine_reason": reason,
                    "since_us": 1234u64,
                }),
            );
            let record = project(&resolved);
            assert!(!record.failure, "an explicit resolution is not itself a failure: {reason}");
            assert_eq!(record.data["quarantine_reason"], json!(reason));
            assert_eq!(record.data["resolution"], json!("released"));
            assert_eq!(record.data["actor"], json!("operator-a"));
            assert_eq!(record.data["since_us"], json!(1234));
            assert_eq!(validate_redacted_record(&record), Ok(()));
        }

        // Projection itself enforces the same closed enum as readback: a
        // forged raw token is not a merely-safe generic field and is omitted
        // before it can poison a durable journal line.
        let invalid_raw = project(&event(
            EventKind::Other("tool.quarantined".to_owned()),
            json!({
                "task_id": 5u64,
                "quarantine_reason": "guessed",
                "since_us": 1u64,
            }),
        ));
        assert!(invalid_raw.failure, "the event kind remains an uncertain failure");
        assert!(invalid_raw.data.get("quarantine_reason").is_none());
        assert_eq!(invalid_raw.data["task_id"], json!(5));
        assert_eq!(validate_redacted_record(&invalid_raw), Ok(()));
        let non_string = project(&event(
            EventKind::Other("tool.quarantined".to_owned()),
            json!({"quarantine_reason": 7, "since_us": 1u64}),
        ));
        assert!(non_string.data.get("quarantine_reason").is_none());
        assert_eq!(validate_redacted_record(&non_string), Ok(()));

        // The validator additionally rejects a hand-edited durable record that
        // already carries an invented token, even with a valid checksum.
        let valid = project(&event(
            EventKind::Other("tool.quarantined".to_owned()),
            json!({"quarantine_reason": "uncertain", "since_us": 1u64}),
        ));
        let mut invented = valid.clone();
        invented.data["quarantine_reason"] = json!("guessed");
        assert!(validate_redacted_record(&invented).is_err());
    }

    #[test]
    fn operator_refusal_and_access_redact_with_correct_failure_classification() {
        let refused = project(&event(
            EventKind::Other("operator.refused".to_owned()),
            json!({
                "operation": "release",
                "reason": "InFlight",
                "authenticated": true,
                "actor": "operator-a",
                "task_scope": 7u64,
                "task_id": 99u64,
                "token": "must-not-leak",
                "authorization": "Bearer must-not-leak",
            }),
        ));
        assert!(refused.failure, "an operator refusal is a failure audit record");
        assert_eq!(refused.kind, "operator.refused");
        assert_eq!(refused.data["operation"], json!("release"));
        assert_eq!(refused.data["authenticated"], json!(true));
        assert_eq!(refused.data["actor"], json!("operator-a"));
        assert_eq!(refused.data["task_scope"], json!(7));
        assert_eq!(refused.data["task_id"], json!(99));
        let text = serde_json::to_string(&refused).unwrap();
        assert!(!text.contains("must-not-leak"), "{text}");
        assert_eq!(validate_redacted_record(&refused), Ok(()));

        let access = project(&event(
            EventKind::Other("operator.access".to_owned()),
            json!({
                "operation": "confirm",
                "actor": "operator-a",
                "result": "ok",
                "decision": "Confirmed",
                "task_scope": 7u64,
                "task_id": 99u64,
                "authorization": "Bearer must-not-leak",
            }),
        ));
        assert!(!access.failure, "an allowed operator action is not itself a failure");
        assert_eq!(access.kind, "operator.access");
        assert_eq!(access.data["operation"], json!("confirm"));
        assert_eq!(access.data["decision"], json!("Confirmed"));
        assert_eq!(access.data["result"], json!("ok"));
        let text = serde_json::to_string(&access).unwrap();
        assert!(!text.contains("must-not-leak"), "{text}");
        assert_eq!(validate_redacted_record(&access), Ok(()));
    }

    #[test]
    fn ring_is_bounded_and_counts_evictions() {
        let mut index = AuditIndex::new(2);
        for seq in 1..=5 {
            let mut event = event(EventKind::RoundStarted, json!({"target": "llm"}));
            event.seq = seq;
            index.record(&event);
        }
        let stats = index.stats();
        assert_eq!(stats.capacity, 2);
        assert_eq!(stats.retained, 2);
        assert_eq!(stats.recorded, 5);
        assert_eq!(stats.dropped, 3);
        assert_eq!(stats.oldest_seq, Some(4));
        assert_eq!(stats.latest_seq, Some(5));
        let snap = index.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].seq, 4);
    }
}
