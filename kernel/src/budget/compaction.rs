//! Compaction planning: which history edits would bring a request back inside
//! the context window, in a fixed order, without executing any of them.
//!
//! The planner only emits `Keep` / `Delete` / `Edit` operations in the shape
//! `history.rs` accepts: one shared zero-based cursor per edit call, an
//! unmentioned tail kept, no zero or out-of-range count, no protected item
//! removed, no tool call separated from its result.

use super::{
    estimate::{BudgetReport, ItemCost},
    limits::TextRule,
    shape::{HistoryShape, Item, Role},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One operation of an edit call, in `history.rs` terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Retain the next `n` original units.
    Keep(usize),
    /// Remove the next `n` original units.
    Delete(usize),
    /// Replace the next `n` original units with one inert user message.
    Edit(usize, String),
}

#[cfg(feature = "sqlite")]
impl From<&Op> for crate::history::Op {
    fn from(op: &Op) -> Self {
        match op {
            Op::Keep(n) => Self::Keep(*n),
            Op::Delete(n) => Self::Delete(*n),
            Op::Edit(n, text) => Self::Edit(*n, text.clone()),
        }
    }
}

#[cfg(feature = "sqlite")]
impl From<Op> for crate::history::Op {
    fn from(op: Op) -> Self {
        match op {
            Op::Keep(n) => Self::Keep(n),
            Op::Delete(n) => Self::Delete(n),
            Op::Edit(n, text) => Self::Edit(n, text),
        }
    }
}

/// The four compaction moves, in the order the planner tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// Drop the oldest unpinned images, keeping the text of their item.
    DropImages,
    /// Delete the oldest items the host marked deletable.
    DeleteItems,
    /// Replace the eligible items of an over-long segment with a placeholder.
    EditSegments,
    /// Cut whole oldest cuttable segments, host only, whatever they contain.
    Truncate,
}

/// Which `history.rs` operations a step exercises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privilege {
    /// The step changes no committed unit.
    None,
    Delete,
    Edit,
    DeleteAndEdit,
}

/// What the executor must hold before it may run a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorization {
    pub privilege: Privilege,
    /// A context-edit grant for the target checkpoint is needed. Ring 0 holds
    /// it by default, Ring 1 by grant, Ring 2 never.
    pub required: bool,
    /// Only the trusted host may run the step. Set for the truncation, which
    /// removes items the host did not mark deletable.
    pub host_only: bool,
}

impl Authorization {
    /// Derive the marker from the operations a step actually carries.
    pub fn of(ops: &[Op], host_only: bool) -> Self {
        let delete = ops.iter().any(|op| matches!(op, Op::Delete(_)));
        let edit = ops.iter().any(|op| matches!(op, Op::Edit(..)));
        Self {
            privilege: match (delete, edit) {
                (true, true) => Privilege::DeleteAndEdit,
                (true, false) => Privilege::Delete,
                (false, true) => Privilege::Edit,
                (false, false) => Privilege::None,
            },
            required: delete || edit,
            host_only,
        }
    }
}

/// Why a step could not be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Blocker {
    /// The policy forbids this move.
    PolicyDisabled { step: StepKind },
    /// Items the host pinned.
    Pinned { items: usize, tokens: u64 },
    /// System and developer items `history.rs` protects.
    Protected { items: usize, tokens: u64 },
    /// Tool calls or results whose partner cannot be removed with them.
    Unpaired { items: usize, tokens: u64 },
    /// Units kept because they are among the newest `keep_recent_items`.
    Recent { items: usize, tokens: u64 },
    /// Items the host marked undeletable that no truncation could reach.
    Undeletable { items: usize, tokens: u64 },
}

/// Why no plan brings the request inside the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Failure {
    /// The report and the history describe different paths.
    ShapeMismatch {
        report_items: usize,
        history_items: usize,
    },
    /// Even with every removable item gone the request is too large. The
    /// planner reports this instead of quietly cutting further.
    OverBudget {
        over_by: u64,
        /// Framing, tools and output reserve: tokens no step can free.
        fixed_tokens: u64,
        blockers: Vec<Blocker>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    Fits,
    Failed(Failure),
}

/// One edit call. Run the operations in order against the checkpoint version
/// produced by the previous step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub kind: StepKind,
    pub ops: Vec<Op>,
    pub authorization: Authorization,
    /// Tokens the step frees.
    pub freed_tokens: u64,
    /// Request total once the step has run.
    pub projected_total: u64,
    /// Indices of the original items the step removes or replaces, ascending.
    pub touched: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPlan {
    pub before_tokens: u64,
    /// Projected request total after every step.
    pub after_tokens: u64,
    pub limit: u64,
    pub steps: Vec<Step>,
    pub outcome: Outcome,
    /// Moves the planner refused to emit, with the reason. Empty in normal
    /// operation; it is filled only when a safety net fires.
    pub notes: Vec<String>,
}

impl CompactionPlan {
    /// True when the budget was sufficient and nothing has to change.
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn fits(&self) -> bool {
        self.outcome == Outcome::Fits
    }

    pub fn failure(&self) -> Option<&Failure> {
        match &self.outcome {
            Outcome::Fits => None,
            Outcome::Failed(failure) => Some(failure),
        }
    }
}

/// What the planner may do. Every move can be switched off; a disabled move
/// shows up as a blocker when the plan fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionPolicy {
    pub drop_images: bool,
    pub delete_items: bool,
    pub edit_segments: bool,
    pub truncate: bool,
    /// A segment is over-long when its current cost exceeds this.
    pub segment_limit: u64,
    /// The newest items are left alone by the first three moves.
    pub keep_recent_items: usize,
    /// Replacement text of an edit that drops images. `{n}` is the number of
    /// dropped images, `{tokens}` their cost, `{segment}` the checkpoint id.
    pub image_marker: String,
    /// Placeholder of an over-long segment. `{n}` is the number of replaced
    /// items, `{tokens}` their cost, `{segment}` the checkpoint id.
    pub placeholder: String,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            drop_images: true,
            delete_items: true,
            edit_segments: true,
            truncate: true,
            segment_limit: 4_096,
            keep_recent_items: 0,
            image_marker: "[images dropped: {n}]".to_owned(),
            placeholder: "[compacted segment {segment}: {n} items, ~{tokens} tokens]".to_owned(),
        }
    }
}

fn render_into(out: &mut String, template: &str, segment: u64, items: usize, tokens: u64) {
    use std::fmt::Write as _;
    let mut rest = template;
    while let Some(pos) = rest.find('{') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if let Some(after) = tail.strip_prefix("{segment}") {
            let _ = write!(out, "{segment}");
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{n}") {
            let _ = write!(out, "{items}");
            rest = after;
        } else if let Some(after) = tail.strip_prefix("{tokens}") {
            let _ = write!(out, "{tokens}");
            rest = after;
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
}

fn render(template: &str, segment: u64, items: usize, tokens: u64) -> String {
    let mut out = String::with_capacity(template.len() + 24);
    render_into(&mut out, template, segment, items, tokens);
    out
}

/// One unit of the history as the planner currently sees it.
#[derive(Debug, Clone)]
struct Unit {
    /// Index of the original item, or of the first item a placeholder replaces.
    origin: usize,
    segment: usize,
    segment_id: u64,
    role: Role,
    call_id: Option<String>,
    /// The host pinned the item, or one of its images.
    pinned: bool,
    deletable: bool,
    tokens: u64,
    image_tokens: u64,
    text: String,
    parts: usize,
    images: usize,
    /// Produced by an `Edit`; the ordinary moves leave it alone.
    placeholder: bool,
}

impl Unit {
    fn from_item(origin: usize, segment: usize, item: &Item, cost: &ItemCost, segment_id: u64) -> Self {
        Self {
            origin,
            segment,
            segment_id,
            role: item.role,
            call_id: item.call_id.clone(),
            pinned: item.pinned || item.images().any(|image| image.pinned),
            deletable: item.deletable,
            tokens: cost.tokens,
            image_tokens: cost.image_tokens,
            text: item.joined_text(),
            parts: item.parts.len(),
            images: item.images().count(),
            placeholder: false,
        }
    }

    fn placeholder(origin: usize, segment: usize, segment_id: u64, text: String, tokens: u64) -> Self {
        Self {
            origin,
            segment,
            segment_id,
            role: Role::User,
            call_id: None,
            pinned: false,
            deletable: false,
            tokens,
            image_tokens: 0,
            text,
            parts: 1,
            images: 0,
            placeholder: true,
        }
    }

    fn is_tool(&self) -> bool {
        self.role.is_tool()
    }

    /// The ordinary moves may remove this unit.
    fn eligible(&self) -> bool {
        self.deletable && !self.pinned && !self.role.is_protected() && !self.placeholder
    }

    /// Compaction and the truncation may replace or cut this unit even when the
    /// host would not let it be deleted outright.
    fn compactable(&self) -> bool {
        !self.pinned && !self.role.is_protected() && !self.placeholder
    }

    /// With `drop_images` switched off, no later move may remove an image,
    /// so a unit that carries one is left alone entirely.
    fn spares_images(&self, protect_images: bool) -> bool {
        !protect_images || self.images == 0
    }

    /// The host truncation may cut this unit, a placeholder included.
    fn cuttable(&self) -> bool {
        !self.pinned && !self.role.is_protected()
    }
}

#[derive(Debug, Clone)]
enum Action {
    Delete,
    Edit(String),
}

impl Action {
    fn replacement(&self, rule: &TextRule) -> u64 {
        match self {
            Self::Delete => 0,
            Self::Edit(text) => rule.message_tokens(text),
        }
    }
}

/// One edit of a step: the units `start..start + len` of the current list.
#[derive(Debug, Clone)]
struct Change {
    start: usize,
    len: usize,
    action: Action,
}

/// Positions of the units that share a call id. A tool unit without a call id
/// is in no group and is therefore never removable.
fn pair_groups(units: &[Unit]) -> HashMap<&str, Vec<usize>> {
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, unit) in units.iter().enumerate() {
        if unit.is_tool() && let Some(id) = unit.call_id.as_deref() {
            groups.entry(id).or_default().push(index);
        }
    }
    groups
}

/// The spans one edit call touches. Changes are sorted by position and do not
/// overlap; adjacent deletions merge into one interval. Each entry is the
/// start, the length and the action of the first change of the interval.
fn intervals(changes: &[Change]) -> Vec<(usize, usize, &Action)> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < changes.len() {
        let change = &changes[index];
        let mut len = change.len;
        let mut next = index + 1;
        if matches!(change.action, Action::Delete) {
            while next < changes.len()
                && changes[next].start == change.start + len
                && matches!(changes[next].action, Action::Delete)
            {
                len += changes[next].len;
                next += 1;
            }
        }
        out.push((change.start, len, &change.action));
        index = next;
    }
    out
}

/// Operations for one edit call over the units as they are before the call.
fn emit(changes: &[Change]) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut cursor = 0usize;
    for (start, len, action) in intervals(changes) {
        if start > cursor {
            ops.push(Op::Keep(start - cursor));
        }
        match action {
            Action::Delete => ops.push(Op::Delete(len)),
            Action::Edit(text) => ops.push(Op::Edit(len, text.clone())),
        }
        cursor = start + len;
    }
    ops
}

/// Apply the actions to the working list. Returns the touched original
/// indices and the tokens freed.
fn apply(units: &mut Vec<Unit>, changes: &[Change], rule: &TextRule) -> (Vec<usize>, u64) {
    let mut touched = Vec::new();
    let mut freed = 0u64;
    let mut next = Vec::with_capacity(units.len());
    let mut cursor = 0usize;
    for change in changes {
        debug_assert!(
            change.start >= cursor && change.start + change.len <= units.len(),
            "changes must be sorted and must not overlap"
        );
        next.extend_from_slice(&units[cursor..change.start]);
        let slice = &units[change.start..change.start + change.len];
        let tokens = slice
            .iter()
            .fold(0u64, |acc, unit| acc.saturating_add(unit.tokens));
        touched.extend(slice.iter().map(|unit| unit.origin));
        match &change.action {
            Action::Delete => freed = freed.saturating_add(tokens),
            Action::Edit(text) => {
                // One replacement message stands for the whole run.
                let replacement = rule.message_tokens(text);
                freed = freed.saturating_add(tokens).saturating_sub(replacement);
                let first = &slice[0];
                next.push(Unit::placeholder(
                    first.origin,
                    first.segment,
                    first.segment_id,
                    text.clone(),
                    replacement,
                ));
            }
        }
        cursor = change.start + change.len;
    }
    next.extend_from_slice(&units[cursor..]);
    *units = next;
    (touched, freed)
}

/// True when any interval would separate a tool call from its result, that is
/// when an interval holds some but not all units of one call id. `history.rs`
/// rejects such an edit call as `Unpaired`.
fn splits_pair(units: &[Unit], changes: &[Change]) -> bool {
    let groups = pair_groups(units);
    intervals(changes).into_iter().any(|(start, len, _)| {
        let mut inside: HashMap<&str, usize> = HashMap::new();
        for unit in &units[start..start + len] {
            if unit.is_tool()
                && let Some(id) = unit.call_id.as_deref()
            {
                *inside.entry(id).or_default() += 1;
            }
        }
        inside
            .iter()
            .any(|(id, count)| *count != groups.get(*id).map_or(0, Vec::len))
    })
}

/// What every move shares: the window to fit into, the token coefficients,
/// the policy, and the plan being built.
struct Moves<'a> {
    limit: u64,
    rule: TextRule,
    policy: &'a CompactionPolicy,
    steps: &'a mut Vec<Step>,
    notes: &'a mut Vec<String>,
}

impl Moves<'_> {
    /// Turn the changes of one move into one step and apply them.
    fn commit(
        &mut self,
        kind: StepKind,
        host_only: bool,
        units: &mut Vec<Unit>,
        changes: Vec<Change>,
        total: &mut u64,
    ) {
        if splits_pair(units, &changes) {
            // Never emit an edit call `history.rs` would reject as `Unpaired`.
            // The moves keep pairs whole, so this is a safety net, and it says so.
            self.notes.push(format!(
                "{kind:?} step skipped: it would separate a tool call from its result"
            ));
            return;
        }
        let ops = emit(&changes);
        let (touched, freed) = apply(units, &changes, &self.rule);
        *total = total.saturating_sub(freed);
        self.steps.push(Step {
            kind,
            authorization: Authorization::of(&ops, host_only),
            ops,
            freed_tokens: freed,
            projected_total: *total,
            touched,
        });
    }
}

/// Move 1: drop the oldest unpinned images. An item that carries only images
/// is deleted; an item that also carries text is replaced by its own text plus
/// a marker, so the words survive. A tool item, a pinned item, an item the
/// host marked undeletable, and an item with a pinned image are left alone.
fn drop_images(
    moves: &mut Moves,
    units: &mut Vec<Unit>,
    total: &mut u64,
) {
    let (limit, rule, policy) = (moves.limit, moves.rule, moves.policy);
    let recent = units.len().saturating_sub(policy.keep_recent_items);
    let mut changes = Vec::new();
    let mut freed = 0u64;
    for (index, unit) in units.iter().enumerate().take(recent) {
        if total.saturating_sub(freed) <= limit {
            break;
        }
        if !unit.eligible() || unit.is_tool() || unit.images == 0 {
            continue;
        }
        let action = if unit.images == unit.parts {
            Action::Delete
        } else {
            let mut text = unit.text.clone();
            if !text.is_empty() {
                text.push('\n');
            }
            render_into(
                &mut text,
                &policy.image_marker,
                unit.segment_id,
                unit.images,
                unit.image_tokens,
            );
            Action::Edit(text)
        };
        let gain = unit.tokens.saturating_sub(action.replacement(&rule));
        if gain == 0 {
            continue;
        }
        freed = freed.saturating_add(gain);
        changes.push(Change {
            start: index,
            len: 1,
            action,
        });
    }
    if freed > 0 {
        moves.commit(StepKind::DropImages, false, units, changes, total);
    }
}

/// Move 2: delete the oldest deletable items, a tool call together with its
/// result, until the request fits. A pair is removed as one interval: every
/// unit between the call and its result must be removable with them, or the
/// pair stays.
fn delete_items(
    moves: &mut Moves,
    units: &mut Vec<Unit>,
    total: &mut u64,
) {
    let (limit, policy) = (moves.limit, moves.policy);
    let groups = pair_groups(units);
    let protect_images = !policy.drop_images;
    let recent = units.len().saturating_sub(policy.keep_recent_items);
    let mut selected = vec![false; units.len()];
    let mut freed = 0u64;
    for index in 0..recent {
        if total.saturating_sub(freed) <= limit {
            break;
        }
        if selected[index] {
            continue;
        }
        let unit = &units[index];
        if unit.is_tool() {
            let Some(members) = unit.call_id.as_deref().and_then(|id| groups.get(id)) else {
                continue;
            };
            if !members
                .iter()
                .all(|&m| {
                    m < recent
                        && units[m].eligible()
                        && units[m].spares_images(protect_images)
                })
            {
                continue;
            }
            let lo = members.iter().copied().min().unwrap_or(index);
            let hi = members.iter().copied().max().unwrap_or(index);
            let whole = (lo..=hi).all(|m| {
                members.contains(&m)
                    || (!units[m].is_tool()
                        && (selected[m]
                            || (units[m].eligible() && units[m].spares_images(protect_images))))
            });
            if !whole {
                continue;
            }
            for m in lo..=hi {
                if !selected[m] {
                    selected[m] = true;
                    freed = freed.saturating_add(units[m].tokens);
                }
            }
        } else if unit.eligible() && unit.spares_images(protect_images) {
            selected[index] = true;
            freed = freed.saturating_add(unit.tokens);
        }
    }
    if freed > 0 {
        let changes = selected
            .iter()
            .enumerate()
            .filter(|(_, on)| **on)
            .map(|(index, _)| Change {
                start: index,
                len: 1,
                action: Action::Delete,
            })
            .collect();
        moves.commit(StepKind::DeleteItems, false, units, changes, total);
    }
}

/// Move 3: for each over-long segment, oldest first, replace its compactable
/// items with a placeholder that stands in for a summary the host may later
/// supply. The planner never invents a summary itself. `deletable` is not
/// required here: the item keeps a placeholder, it is not dropped. A pair is
/// replaced only when the whole span from its call to its result lies in one
/// unbroken run, so an interval never separates the two.
fn edit_segments(
    moves: &mut Moves,
    units: &mut Vec<Unit>,
    total: &mut u64,
) {
    let (limit, rule, policy) = (moves.limit, moves.rule, moves.policy);
    let groups = pair_groups(units);
    let protect_images = !policy.drop_images;
    let recent = units.len().saturating_sub(policy.keep_recent_items);
    let mut order: Vec<usize> = Vec::new();
    for unit in units.iter() {
        if order.last() != Some(&unit.segment) {
            order.push(unit.segment);
        }
    }
    let mut changes = Vec::new();
    let mut positions = Vec::new();
    let mut ok = vec![false; units.len()];
    let mut freed = 0u64;
    for segment in order {
        if total.saturating_sub(freed) <= limit {
            break;
        }
        let segment_tokens = units
            .iter()
            .filter(|unit| unit.segment == segment)
            .fold(0u64, |acc, unit| acc.saturating_add(unit.tokens));
        if segment_tokens <= policy.segment_limit {
            continue;
        }
        positions.clear();
        positions.extend((0..recent).filter(|&index| units[index].segment == segment));
        ok.fill(false);
        for &index in &positions {
            let unit = &units[index];
            if !unit.is_tool() && unit.compactable() && unit.spares_images(protect_images) {
                ok[index] = true;
            }
        }
        // Pairs join in a fixpoint: a pair nested inside another pair's span
        // is accepted once the outer span is known to be one run.
        let mut grew = true;
        while grew {
            grew = false;
            for &index in &positions {
                let unit = &units[index];
                if !unit.is_tool() || ok[index] {
                    continue;
                }
                let Some(members) = unit.call_id.as_deref().and_then(|id| groups.get(id)) else {
                    continue;
                };
                if !members.iter().all(|&m| {
                    m < recent
                        && units[m].segment == segment
                        && units[m].compactable()
                        && units[m].spares_images(protect_images)
                }) {
                    continue;
                }
                let lo = members.iter().copied().min().unwrap_or(index);
                let hi = members.iter().copied().max().unwrap_or(index);
                if (lo..=hi).all(|m| ok[m] || members.contains(&m)) {
                    for &m in members {
                        ok[m] = true;
                    }
                    grew = true;
                }
            }
        }
        let mut cursor = 0;
        while cursor < positions.len() {
            if !ok[positions[cursor]] {
                cursor += 1;
                continue;
            }
            let start = cursor;
            while cursor < positions.len() && ok[positions[cursor]] {
                cursor += 1;
            }
            let run = &positions[start..cursor];
            let tokens = run
                .iter()
                .fold(0u64, |acc, &index| acc.saturating_add(units[index].tokens));
            let text = render(
                &policy.placeholder,
                units[run[0]].segment_id,
                run.len(),
                tokens,
            );
            let replacement = rule.message_tokens(&text);
            if replacement >= tokens {
                continue;
            }
            changes.push(Change {
                start: run[0],
                len: run.len(),
                action: Action::Edit(text),
            });
            freed = freed.saturating_add(tokens).saturating_sub(replacement);
        }
    }
    if freed > 0 {
        moves.commit(StepKind::EditSegments, false, units, changes, total);
    }
}

/// Move 4: cut whole segments, oldest first, until the request fits. A segment
/// is cut only when none of its units is pinned or protected, none is among
/// the newest `keep_recent_items`, and no tool unit would leave its partner
/// behind; a segment that cannot be cut is kept and the walk goes on with the
/// next one. `deletable` does not apply here: this is the host clearing a
/// stretch of context, and it is marked host only.
fn truncation_group_end(
    units: &[Unit],
    start: usize,
    end: usize,
    recent: usize,
    protect_images: bool,
    groups: &HashMap<&str, Vec<usize>>,
) -> Option<usize> {
    let eligible = |span: &[Unit]| {
        span.iter().all(|unit| {
            unit.cuttable()
                && unit.spares_images(protect_images)
                && (!unit.is_tool() || unit.call_id.is_some())
        })
    };
    if end > recent || !eligible(&units[start..end]) {
        return None;
    }
    let mut group_end = end;
    loop {
        let mut extend = group_end;
        for unit in &units[start..group_end] {
            if !unit.is_tool() {
                continue;
            }
            let id = unit.call_id.as_deref()?;
            let members = groups.get(id)?;
            for &member in members {
                if member < start {
                    return None;
                }
                if member >= group_end {
                    let mut member_end = member + 1;
                    while member_end < units.len()
                        && units[member_end].segment == units[member].segment
                    {
                        member_end += 1;
                    }
                    extend = extend.max(member_end);
                }
            }
        }
        if extend == group_end {
            return (group_end <= recent && eligible(&units[start..group_end]))
                .then_some(group_end);
        }
        if extend > recent {
            return None;
        }
        group_end = extend;
    }
}

fn truncate(
    moves: &mut Moves,
    units: &mut Vec<Unit>,
    total: &mut u64,
) {
    let limit = moves.limit;
    let protect_images = !moves.policy.drop_images;
    let keep_recent_items = moves.policy.keep_recent_items;
    let groups = pair_groups(units);
    let recent = units.len().saturating_sub(keep_recent_items);
    let mut changes = Vec::new();
    let mut freed = 0u64;
    let mut start = 0;
    while start < units.len() {
        if total.saturating_sub(freed) <= limit {
            break;
        }
        let segment = units[start].segment;
        let mut end = start;
        while end < units.len() && units[end].segment == segment {
            end += 1;
        }
        if let Some(group_end) =
            truncation_group_end(units, start, end, recent, protect_images, &groups)
        {
            freed = freed.saturating_add(
                units[start..group_end]
                    .iter()
                    .fold(0u64, |acc, unit| acc.saturating_add(unit.tokens)),
            );
            changes.push(Change {
                start,
                len: group_end - start,
                action: Action::Delete,
            });
            start = group_end;
        } else {
            start = end;
        }
    }
    if freed > 0 {
        moves.commit(StepKind::Truncate, true, units, changes, total);
    }
}

fn blockers(units: &[Unit], policy: &CompactionPolicy) -> Vec<Blocker> {
    let groups = pair_groups(units);
    let protect_images = !policy.drop_images;
    let recent = units.len().saturating_sub(policy.keep_recent_items);
    let mut pinned = (0usize, 0u64);
    let mut protected = (0usize, 0u64);
    let mut unpaired = (0usize, 0u64);
    let mut kept_recent = (0usize, 0u64);
    let mut undeletable = (0usize, 0u64);
    for (index, unit) in units.iter().enumerate() {
        let stuck_pair = unit.is_tool()
            && !unit
                .call_id
                .as_deref()
                .and_then(|id| groups.get(id))
                .is_some_and(|members| members.iter().all(|&m| units[m].compactable()));
        let bucket = if unit.pinned {
            &mut pinned
        } else if unit.role.is_protected() {
            &mut protected
        } else if stuck_pair {
            &mut unpaired
        } else if protect_images && unit.images > 0 {
            // Reported by `PolicyDisabled { step: DropImages }`.
            continue;
        } else if index >= recent {
            &mut kept_recent
        } else if unit.placeholder {
            // A placeholder is stranded by its segment, not by its own flags.
            continue;
        } else if !unit.deletable {
            &mut undeletable
        } else {
            continue;
        };
        bucket.0 += 1;
        bucket.1 = bucket.1.saturating_add(unit.tokens);
    }
    let mut out = Vec::new();
    for (step, enabled) in [
        (StepKind::DropImages, policy.drop_images),
        (StepKind::DeleteItems, policy.delete_items),
        (StepKind::EditSegments, policy.edit_segments),
        (StepKind::Truncate, policy.truncate),
    ] {
        if !enabled {
            out.push(Blocker::PolicyDisabled { step });
        }
    }
    if pinned.0 > 0 {
        out.push(Blocker::Pinned {
            items: pinned.0,
            tokens: pinned.1,
        });
    }
    if protected.0 > 0 {
        out.push(Blocker::Protected {
            items: protected.0,
            tokens: protected.1,
        });
    }
    if unpaired.0 > 0 {
        out.push(Blocker::Unpaired {
            items: unpaired.0,
            tokens: unpaired.1,
        });
    }
    if kept_recent.0 > 0 {
        out.push(Blocker::Recent {
            items: kept_recent.0,
            tokens: kept_recent.1,
        });
    }
    if undeletable.0 > 0 {
        out.push(Blocker::Undeletable {
            items: undeletable.0,
            tokens: undeletable.1,
        });
    }
    out
}

/// Plan the edits that bring the request behind `report` inside its window.
///
/// The order never changes: drop images, delete deletable items, compact
/// over-long segments, cut whole segments. Each move stops as soon as the
/// projected total fits, and a move that would free nothing is not emitted.
/// The plan is empty when the budget is already sufficient. Nothing is executed.
pub fn plan_compaction(
    report: &BudgetReport,
    history: &HistoryShape,
    policy: &CompactionPolicy,
) -> CompactionPlan {
    let flat: Vec<(usize, &Item)> = history.items().collect();
    let consistent = flat.len() == report.items.len()
        && flat
            .iter()
            .zip(&report.items)
            .all(|((_, item), cost)| item.parts.len() == cost.parts);
    if !consistent {
        return CompactionPlan {
            before_tokens: report.total_tokens,
            after_tokens: report.total_tokens,
            limit: report.limit,
            steps: Vec::new(),
            outcome: Outcome::Failed(Failure::ShapeMismatch {
                report_items: report.items.len(),
                history_items: flat.len(),
            }),
            notes: Vec::new(),
        };
    }

    let mut units: Vec<Unit> = Vec::with_capacity(flat.len());
    for (origin, ((segment, item), cost)) in flat.iter().zip(&report.items).enumerate() {
        let segment_id = report
            .segments
            .get(*segment)
            .map_or(*segment as u64, |s| s.id);
        units.push(Unit::from_item(origin, *segment, item, cost, segment_id));
    }

    let limit = report.limit;
    let mut total = report.total_tokens;
    // A maxed total is an upper-bound sentinel regardless of the context
    // window: saturating arithmetic may hide an exact cost larger than
    // `u64::MAX`. The estimator deliberately reports `fits = false` (even
    // when the representable values compare equal against a max-sized
    // context). Never emit edits based on an unknown total: subtracting
    // known item costs from the sentinel could otherwise turn it into a
    // bogus `Fits` plan.
    if !report.fits && total == u64::MAX {
        return CompactionPlan {
            before_tokens: total,
            after_tokens: total,
            limit,
            steps: Vec::new(),
            outcome: Outcome::Failed(Failure::OverBudget {
                over_by: report.over_tokens.max(1),
                fixed_tokens: report.fixed_tokens(),
                blockers: blockers(&units, policy),
            }),
            notes: vec![
                "saturated token total is an upper-bound sentinel; compaction cannot prove a fit"
                    .to_owned(),
            ],
        };
    }
    let mut steps = Vec::new();
    let mut notes = Vec::new();
    if total > limit {
        let mut moves = Moves {
            limit,
            rule: report.model.text,
            policy,
            steps: &mut steps,
            notes: &mut notes,
        };
        if policy.drop_images {
            drop_images(&mut moves, &mut units, &mut total);
        }
        if total > limit && policy.delete_items {
            delete_items(&mut moves, &mut units, &mut total);
        }
        if total > limit && policy.edit_segments {
            edit_segments(&mut moves, &mut units, &mut total);
        }
        if total > limit && policy.truncate {
            truncate(&mut moves, &mut units, &mut total);
        }
    }

    let outcome = if total <= limit {
        Outcome::Fits
    } else {
        Outcome::Failed(Failure::OverBudget {
            over_by: total - limit,
            fixed_tokens: report.fixed_tokens(),
            blockers: blockers(&units, policy),
        })
    };
    CompactionPlan {
        before_tokens: report.total_tokens,
        after_tokens: total,
        limit,
        steps,
        outcome,
        notes,
    }
}
