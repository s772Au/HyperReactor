//! Aggregation projections over the observability event stream.
//!
//! A `Projection` folds events into the views the panel renders: triggers,
//! round timelines, effects, grants, config diffs, admission, frames,
//! programs, cancellations, emergency stops and the summary metrics.
//!
//! Definitions, field names and metric formulas are specified in
//! `docs/OBSERVABILITY.md`; the inline `hrt-core` script in
//! `browser/panel.html` mirrors them for the panel page.

use super::event::{EventKind, ObsEvent, TriggerRef};
use super::{number, percentile, text};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Retained trigger-generation views. Unlike the other view bounds this is a
/// crate-internal fixed limit (not a public config field); live generations
/// may temporarily exceed it so an active slot is never silently omitted.
const MAX_TRIGGERS: usize = 256;

/// Retention bounds of a projection. Counters are never bounded; the
/// per-item views keep the most recent entries.
#[derive(Clone, Debug)]
pub struct ProjectionConfig {
    pub max_rounds: usize,
    pub max_effects: usize,
    pub max_grants: usize,
    pub max_config_changes: usize,
    pub max_admission: usize,
    pub max_cancellations: usize,
    pub max_programs: usize,
    pub max_samples: usize,
    pub max_feeds: usize,
}

impl Default for ProjectionConfig {
    fn default() -> Self {
        Self {
            max_rounds: 256,
            max_effects: 512,
            max_grants: 256,
            max_config_changes: 128,
            max_admission: 128,
            max_cancellations: 128,
            max_programs: 256,
            max_samples: 4096,
            max_feeds: 64,
        }
    }
}

impl ProjectionConfig {
    fn sanitized(self) -> Self {
        Self {
            max_rounds: self.max_rounds.max(1),
            max_effects: self.max_effects.max(1),
            max_grants: self.max_grants.max(1),
            max_config_changes: self.max_config_changes.max(1),
            max_admission: self.max_admission.max(1),
            max_cancellations: self.max_cancellations.max(1),
            max_programs: self.max_programs.max(1),
            max_samples: self.max_samples.max(1),
            max_feeds: self.max_feeds.max(1),
        }
    }
}

/// One trigger as seen through the event stream.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TriggerView {
    // Arbitrary configuration text is exposed only by the raw panel endpoint.
    #[serde(skip)]
    pub group: Option<String>,
    #[serde(skip)]
    pub labels: Vec<String>,
    pub label: String,
    pub kernel: u64,
    pub slot: u64,
    pub generation: u64,
    pub status: Option<String>,
    pub config_version: Option<u64>,
    pub source: Option<String>,
    pub fires: u64,
    pub pre_rolls: u64,
    pub rounds: u64,
    pub inflight: u64,
    pub next_due_us: Option<u64>,
    pub last_error: Option<String>,
    pub finish_reason: Option<String>,
    pub created_at_us: u64,
    pub updated_at_us: u64,
}

impl TriggerView {
    fn new(reference: TriggerRef, at_us: u64) -> Self {
        Self {
            label: reference.label(),
            kernel: reference.kernel,
            slot: reference.slot,
            generation: reference.generation,
            created_at_us: at_us,
            updated_at_us: at_us,
            ..Self::default()
        }
    }
}

/// Timeline of one round.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RoundView {
    pub round: u64,
    pub trigger: Option<String>,
    pub target: Option<String>,
    pub started_us: Option<u64>,
    pub assembled_us: Option<u64>,
    pub first_token_us: Option<u64>,
    pub first_action_us: Option<u64>,
    pub committed_us: Option<u64>,
    pub finished_us: Option<u64>,
    pub aborted_us: Option<u64>,
    pub outcome: Option<String>,
    pub abort_reason: Option<String>,
    pub branch: Option<String>,
    /// Every unique effect attributed to this round: direct plus derived.
    pub effects: u64,
    /// Effects queued directly by this round.
    pub direct_effects: u64,
    /// Macro-step effects whose direct parent round is this round.
    pub derived_effects: u64,
    /// Top-level ancestor round; a root names itself. Old fixtures keep null.
    pub root_round: Option<u64>,
    pub parent_round: Option<u64>,
    pub origin: Option<String>,
    pub invocation: Option<u64>,
    pub step: Option<String>,
    pub via: Option<String>,
}

/// One effect. Direct effects are keyed by `(round, effect_id)`; a macro-step
/// effect has no round and is keyed by its attribution `(invocation, id, step)`
/// so equal local effect ids of concurrent macros never merge. An event with
/// neither a round nor macro attribution still gets its own `anon:N` entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct EffectView {
    pub key: String,
    pub effect_id: Option<u64>,
    pub round: Option<u64>,
    pub trigger: Option<String>,
    pub op: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub queued_us: Option<u64>,
    pub dispatched_us: Option<u64>,
    pub settled_us: Option<u64>,
    /// `direct`, `macro_step` or `unattributed`.
    pub origin: Option<String>,
    pub derived: bool,
    pub root_round: Option<u64>,
    pub parent_round: Option<u64>,
    pub invocation: Option<u64>,
    pub step: Option<String>,
    /// The macro runner's step ticket (distinct from the device `ticket`).
    pub step_ticket: Option<u64>,
    pub stream: Option<Vec<u64>>,
    /// Adapter ticket of a dispatched/settled device request.
    pub ticket: Option<u64>,
}

/// One `grant.changed` event.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GrantView {
    pub at_us: u64,
    pub trigger: Option<String>,
    pub holder: Option<String>,
    pub verb: Option<String>,
    pub path: Option<String>,
    pub level: Option<String>,
    pub action: Option<String>,
    pub source: Option<String>,
    pub cascaded: bool,
}

/// One field of a `trigger.config_changed` diff.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FieldChange {
    pub path: String,
    pub before: Value,
    pub after: Value,
}

/// One `trigger.config_changed` event with its before/after diff.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ConfigChangeView {
    pub at_us: u64,
    pub trigger: Option<String>,
    pub version: Option<u64>,
    pub actor: Option<String>,
    pub changes: Vec<FieldChange>,
}

/// One `admission.wait` or `admission.denied` event.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AdmissionRecord {
    pub at_us: u64,
    pub kind: String,
    pub reason: Option<String>,
    pub waited_us: Option<u64>,
    pub round: Option<u64>,
    pub trigger: Option<String>,
}

/// Admission rollup.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AdmissionView {
    pub waits: u64,
    pub denied: u64,
    pub total_wait_us: u64,
    pub max_wait_us: u64,
    pub last_reason: Option<String>,
    pub recent: Vec<AdmissionRecord>,
}

/// Frame counters of one feed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FeedView {
    pub feed: String,
    pub captured: u64,
    pub dropped: u64,
    pub selected: u64,
    pub missing: u64,
    pub first_us: Option<u64>,
    pub last_us: Option<u64>,
    pub actual_fps: f64,
    /// Most recent `frame.dropped` reason of this feed.
    pub drop_reason: Option<String>,
}

/// Frame rollup over all feeds.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FrameStats {
    pub captured: u64,
    pub dropped: u64,
    pub selected: u64,
    pub missing: u64,
    pub actual_fps: f64,
    /// Most recent `frame.dropped` reason across feeds.
    pub last_drop_reason: Option<String>,
    pub feeds: Vec<FeedView>,
}

/// One program queue entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProgramView {
    pub key: String,
    pub program: String,
    pub function: String,
    pub instance: Option<String>,
    pub state: String,
    pub status: Option<String>,
    pub reason: Option<String>,
    pub round: Option<u64>,
    pub trigger: Option<String>,
    pub enqueued_us: Option<u64>,
    pub started_us: Option<u64>,
    pub finished_us: Option<u64>,
}

/// Program queue rollup.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProgramStats {
    pub queue_depth: u64,
    pub running: u64,
    pub active: Vec<ProgramView>,
    pub recent: Vec<ProgramView>,
}

/// One cancellation with its reason.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CancellationView {
    pub at_us: u64,
    pub scope: String,
    pub id: String,
    pub reason: Option<String>,
    pub trigger: Option<String>,
}

/// Emergency stop rollup.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct EstopView {
    pub count: u64,
    pub last_at_us: Option<u64>,
    pub last_reason: Option<String>,
    pub last_source: Option<String>,
}

/// Percentiles of one latency series, in microseconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LatencyStats {
    pub count: u64,
    pub min: Option<u64>,
    pub p50: Option<u64>,
    pub p90: Option<u64>,
    pub p99: Option<u64>,
    pub max: Option<u64>,
}

/// The three latency series of the summary.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LatencySeries {
    pub first_token: LatencyStats,
    pub first_action: LatencyStats,
    pub device_commit: LatencyStats,
}

/// Summary metrics.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Metrics {
    pub actions: u64,
    pub rounds: u64,
    pub wall_us: u64,
    pub action_rate_per_s: f64,
    pub decision_rate_per_s: f64,
    pub latency_us: LatencySeries,
}

/// Event counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub events: u64,
    pub triggers: u64,
    pub rounds: u64,
    pub effects_queued: u64,
    pub effects_dispatched: u64,
    pub effects_applied: u64,
    pub effects_rejected: u64,
    pub effects_uncertain: u64,
    /// Effect events that carried no `round`; each one keeps its own entry.
    pub effects_without_round: u64,
    pub actions: u64,
    pub config_changes: u64,
    pub grants: u64,
    pub admission_waits: u64,
    pub admission_denied: u64,
    pub cancellations: u64,
    pub programs_enqueued: u64,
    pub programs_started: u64,
    pub programs_finished: u64,
    pub programs_cancelled: u64,
    pub estops: u64,
}

/// Everything the panel needs, in one serializable value.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Summary {
    pub seq: u64,
    pub at_us: u64,
    pub first_at_us: Option<u64>,
    pub last_at_us: u64,
    pub wall_us: u64,
    /// Events evicted by the bus; filled in by the transport.
    pub dropped: u64,
    /// Events the projection never saw because the ring had evicted them.
    pub gaps: u64,
    pub counts: Counts,
    pub triggers: Vec<TriggerView>,
    pub rounds: Vec<RoundView>,
    pub effects: Vec<EffectView>,
    pub grants: Vec<GrantView>,
    pub config_changes: Vec<ConfigChangeView>,
    pub admission: AdmissionView,
    pub frames: FrameStats,
    pub programs: ProgramStats,
    pub cancellations: Vec<CancellationView>,
    pub estop: EstopView,
    pub metrics: Metrics,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EffectKey {
    Id { round: u64, id: u64 },
    Macro { invocation: u64, id: Option<u64>, step: Option<String> },
    Anon { ordinal: u64 },
}

#[derive(Clone, Debug, Default)]
struct FeedCounters {
    captured: u64,
    dropped: u64,
    selected: u64,
    missing: u64,
    first_us: Option<u64>,
    last_us: Option<u64>,
    drop_reason: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct AdmissionCounters {
    waits: u64,
    denied: u64,
    total_wait_us: u64,
    max_wait_us: u64,
    last_reason: Option<String>,
}

/// Folded view of an event stream.
#[derive(Clone, Debug, Default)]
pub struct Projection {
    config: ProjectionConfig,
    seq: u64,
    first_at_us: Option<u64>,
    last_at_us: u64,
    gaps: u64,
    counts: Counts,
    triggers: HashMap<TriggerRef, TriggerView>,
    trigger_order: VecDeque<TriggerRef>,
    live_triggers: HashSet<TriggerRef>,
    rounds: HashMap<u64, RoundView>,
    round_order: VecDeque<u64>,
    open_rounds: HashMap<u64, Option<TriggerRef>>,
    open_order: VecDeque<u64>,
    effects: HashMap<EffectKey, EffectView>,
    effect_order: VecDeque<EffectKey>,
    anon_effects: u64,
    grants: VecDeque<GrantView>,
    config_changes: VecDeque<ConfigChangeView>,
    admission: AdmissionCounters,
    admission_recent: VecDeque<AdmissionRecord>,
    feeds: BTreeMap<String, FeedCounters>,
    programs: HashMap<String, ProgramView>,
    program_order: VecDeque<String>,
    program_recent: VecDeque<ProgramView>,
    program_seq: u64,
    cancellations: VecDeque<CancellationView>,
    estop: EstopView,
    frame_drop_reason: Option<String>,
    first_token_samples: VecDeque<u64>,
    first_action_samples: VecDeque<u64>,
    device_commit_samples: VecDeque<u64>,
}

impl Projection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: ProjectionConfig) -> Self {
        Self {
            config: config.sanitized(),
            ..Self::default()
        }
    }

    pub fn config(&self) -> &ProjectionConfig {
        &self.config
    }

    /// Highest applied sequence number.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Events that were evicted before this projection could read them.
    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    /// Record events the ring evicted before they reached the projection.
    pub fn note_gap(&mut self, missed: u64) {
        self.gaps = self.gaps.saturating_add(missed);
    }

    /// Wall clock covered by the applied events.
    pub fn wall_us(&self) -> u64 {
        match self.first_at_us {
            Some(first) => self.last_at_us.saturating_sub(first),
            None => 0,
        }
    }

    /// Fold one event. Unknown kinds only advance the counters.
    pub fn apply(&mut self, event: &ObsEvent) {
        self.counts.events += 1;
        if event.seq > self.seq {
            self.seq = event.seq;
        }
        self.first_at_us = Some(
            self.first_at_us
                .map_or(event.at_us, |first| first.min(event.at_us)),
        );
        if event.at_us > self.last_at_us {
            self.last_at_us = event.at_us;
        }
        match &event.kind {
            EventKind::TriggerCreated => self.trigger_created(event),
            EventKind::TriggerConfigChanged => self.trigger_config_changed(event),
            EventKind::TriggerStateChanged => self.trigger_state_changed(event),
            EventKind::TriggerFired => self.trigger_fired(event),
            EventKind::TriggerPreRoll => self.trigger_pre_roll(event),
            EventKind::TriggerFinished => self.trigger_finished(event),
            EventKind::RoundStarted => self.round_started(event),
            EventKind::RoundAssembled => self.round_assembled(event),
            EventKind::RoundFirstToken => self.round_first_token(event),
            EventKind::RoundFirstAction => self.round_first_action(event),
            EventKind::RoundCommitted => self.round_committed(event),
            EventKind::RoundFinished => self.round_finished(event),
            EventKind::RoundAborted => self.round_aborted(event),
            EventKind::EffectQueued => self.effect_queued(event),
            EventKind::EffectDispatched => self.effect_dispatched(event),
            EventKind::EffectApplied => self.effect_applied(event),
            EventKind::EffectRejected => self.effect_rejected(event),
            EventKind::EffectUncertain => self.effect_uncertain(event),
            EventKind::GrantChanged => self.grant_changed(event),
            EventKind::AdmissionWait => self.admission_wait(event),
            EventKind::AdmissionDenied => self.admission_denied(event),
            EventKind::FrameCaptured => self.frame_captured(event),
            EventKind::FrameDropped => self.frame_counted(event, FrameCount::Dropped),
            EventKind::FrameSelected => self.frame_counted(event, FrameCount::Selected),
            EventKind::FrameMissing => self.frame_counted(event, FrameCount::Missing),
            EventKind::ProgramEnqueued => self.program_enqueued(event),
            EventKind::ProgramStarted => self.program_started(event),
            EventKind::ProgramFinished => self.program_finished(event),
            EventKind::ProgramCancelled => self.program_cancelled(event),
            EventKind::Estop => self.estop(event),
            EventKind::Other(_) => {}
        }
    }

    /// Fold a batch of events in order.
    pub fn apply_all<'a>(&mut self, events: impl IntoIterator<Item = &'a ObsEvent>) {
        for event in events {
            self.apply(event);
        }
    }

    /// Whether `reference` must stay in the retained trigger views: an active
    /// trigger or open round still points at it, or it is the newest
    /// non-terminal generation of its kernel/slot. `incoming` is the reference
    /// this event will insert, if any; a newer generation supersedes the old.
    fn trigger_protected(&self, reference: TriggerRef, incoming: Option<TriggerRef>) -> bool {
        if self.live_triggers.contains(&reference) {
            return true;
        }
        if self
            .open_rounds
            .values()
            .flatten()
            .any(|open| *open == reference)
        {
            return true;
        }
        if let Some(incoming) = incoming
            && incoming.kernel == reference.kernel
            && incoming.slot == reference.slot
            && incoming.generation > reference.generation
        {
            return false;
        }
        if self.triggers.len() > MAX_TRIGGERS
            && self
                .triggers
                .get(&reference)
                .is_some_and(trigger_is_terminal)
        {
            // Once live views have caused a temporary overflow, terminal
            // history becomes reclaimable. At the normal bound, keep the
            // existing newest-generation protection rules below.
            return false;
        }
        !self.triggers.keys().any(|other| {
            other.kernel == reference.kernel
                && other.slot == reference.slot
                && other.generation > reference.generation
        })
    }

    /// Evict one unprotected view to make room for `incoming`: rotate through
    /// the FIFO order, preferring finished/terminal generations first and
    /// falling back to the oldest unprotected generation.
    fn evict_one_trigger(&mut self, incoming: Option<TriggerRef>) -> bool {
        let candidate = [true, false].into_iter().find_map(|terminal_only| {
            self.trigger_order.iter().copied().find(|reference| {
                self.triggers.get(reference).is_some_and(|view| {
                    (!terminal_only || trigger_is_terminal(view))
                        && !self.trigger_protected(*reference, incoming)
                })
            })
        });
        let Some(candidate) = candidate else {
            return false;
        };
        self.triggers.remove(&candidate);
        if let Some(position) = self
            .trigger_order
            .iter()
            .position(|item| *item == candidate)
        {
            self.trigger_order.remove(position);
        }
        true
    }

    fn trigger_view(&mut self, reference: TriggerRef, at_us: u64) -> Option<&mut TriggerView> {
        if !self.triggers.contains_key(&reference) {
            while self.triggers.len() >= MAX_TRIGGERS && self.evict_one_trigger(Some(reference)) {}
            if self.triggers.len() >= MAX_TRIGGERS && !self.live_triggers.contains(&reference) {
                // Every retained view is protected and the incoming reference
                // is historical. Keep live references visible even while the
                // bounded historical window is temporarily over capacity.
                return None;
            }
            self.triggers
                .insert(reference, TriggerView::new(reference, at_us));
            self.trigger_order.push_back(reference);
        }
        self.triggers.get_mut(&reference)
    }

    fn trim_trigger_history(&mut self) {
        while self.triggers.len() > MAX_TRIGGERS && self.evict_one_trigger(None) {}
    }

    fn trigger_created(&mut self, event: &ObsEvent) {
        let Some(reference) = event.trigger_ref() else {
            return;
        };
        let status = text(&event.data, "status").unwrap_or_else(|| "running".to_string());
        let terminal = trigger_status_is_terminal(&status);
        if terminal {
            self.live_triggers.remove(&reference);
        } else {
            self.live_triggers.insert(reference);
        }
        let Some(view) = self.trigger_view(reference, event.at_us) else {
            return;
        };
        view.updated_at_us = event.at_us;
        view.group = text(&event.data, "group");
        view.labels = trigger_labels(&event.data["labels"]);
        view.status = Some(status);
        if let Some(version) = first_number(&event.data, &["config_version", "version"]) {
            view.config_version = Some(version);
        }
        if let Some(source) = text(&event.data, "source") {
            view.source = Some(source);
        }
        if let Some(due) = number(&event.data, "next_due_us") {
            view.next_due_us = Some(due);
        }
        if terminal {
            self.trim_trigger_history();
        }
    }

    fn trigger_config_changed(&mut self, event: &ObsEvent) {
        self.counts.config_changes += 1;
        let reference = event.trigger_ref();
        let version = first_number(&event.data, &["version", "config_version"]);
        if let Some(reference) = reference
            && let Some(view) = self.trigger_view(reference, event.at_us)
        {
            view.updated_at_us = event.at_us;
            if let Some(items) = event.data["changes"].as_array() {
                for item in items {
                    match item["path"].as_str() {
                        Some("identity.group") => view.group = text(item, "after"),
                        Some("identity.labels") => view.labels = trigger_labels(&item["after"]),
                        _ => {}
                    }
                }
            }
            if let Some(version) = version {
                view.config_version = Some(version);
            }
        }
        let changes = event
            .data
            .get("changes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let path = item.get("path").and_then(Value::as_str)?.to_string();
                        Some(FieldChange {
                            path,
                            before: item.get("before").cloned().unwrap_or(Value::Null),
                            after: item.get("after").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        push_bounded(
            &mut self.config_changes,
            ConfigChangeView {
                at_us: event.at_us,
                trigger: reference.map(|reference| reference.label()),
                version,
                // `actor` is the documented name; `from` is accepted as the
                // same "who changed it" field so the default view always shows
                // the operator.
                actor: text(&event.data, "actor").or_else(|| text(&event.data, "from")),
                changes,
            },
            self.config.max_config_changes,
        );
    }

    fn trigger_state_changed(&mut self, event: &ObsEvent) {
        let Some(reference) = event.trigger_ref() else {
            return;
        };
        let status = (event.data["scope"] != "capabilities")
            .then(|| text(&event.data, "to"))
            .flatten();
        let terminal = status.as_deref().is_some_and(trigger_status_is_terminal);
        if terminal {
            self.live_triggers.remove(&reference);
        } else if status.is_some() {
            self.live_triggers.insert(reference);
        }
        let Some(view) = self.trigger_view(reference, event.at_us) else {
            return;
        };
        view.updated_at_us = event.at_us;
        if let Some(status) = status {
            view.status = Some(status);
        }
        if let Some(error) = text(&event.data, "error") {
            view.last_error = Some(error);
        }
        if let Some(due) = number(&event.data, "next_due_us") {
            view.next_due_us = Some(due);
        }
        if terminal {
            self.trim_trigger_history();
        }
    }

    fn trigger_fired(&mut self, event: &ObsEvent) {
        let Some(reference) = event.trigger_ref() else {
            return;
        };
        self.live_triggers.insert(reference);
        let Some(view) = self.trigger_view(reference, event.at_us) else {
            return;
        };
        view.fires += 1;
        view.updated_at_us = event.at_us;
        if let Some(due) = number(&event.data, "next_due_us") {
            view.next_due_us = Some(due);
        }
    }

    fn trigger_pre_roll(&mut self, event: &ObsEvent) {
        let Some(reference) = event.trigger_ref() else {
            return;
        };
        self.live_triggers.insert(reference);
        let Some(view) = self.trigger_view(reference, event.at_us) else {
            return;
        };
        view.pre_rolls += 1;
        view.updated_at_us = event.at_us;
    }

    fn trigger_finished(&mut self, event: &ObsEvent) {
        let Some(reference) = event.trigger_ref() else {
            return;
        };
        self.live_triggers.remove(&reference);
        let Some(view) = self.trigger_view(reference, event.at_us) else {
            return;
        };
        view.updated_at_us = event.at_us;
        view.status = Some(text(&event.data, "status").unwrap_or_else(|| "finished".to_string()));
        view.finish_reason = text(&event.data, "reason");
        view.next_due_us = None;
        self.trim_trigger_history();
    }

    /// Ensure the round view exists and return its mutable view.
    fn round_event(&mut self, event: &ObsEvent) -> Option<&mut RoundView> {
        let id = event.round?;
        if !self.rounds.contains_key(&id) {
            while self.rounds.len() >= self.config.max_rounds {
                let Some(old) = self.round_order.pop_front() else {
                    break;
                };
                self.rounds.remove(&old);
            }
            self.round_order.push_back(id);
        }
        Some(self.rounds.entry(id).or_insert_with(|| RoundView {
            round: id,
            ..RoundView::default()
        }))
    }

    fn close_round(&mut self, id: u64) {
        if self.open_rounds.remove(&id).is_some()
            && let Some(position) = self.open_order.iter().position(|open| *open == id)
        {
            self.open_order.remove(position);
        }
    }

    fn round_started(&mut self, event: &ObsEvent) {
        let Some(id) = event.round else {
            return;
        };
        self.counts.rounds += 1;
        let reference = event.trigger_ref();
        if !self.open_rounds.contains_key(&id) {
            while self.open_rounds.len() >= self.config.max_rounds {
                let Some(old) = self.open_order.pop_front() else {
                    break;
                };
                self.open_rounds.remove(&old);
            }
            self.open_order.push_back(id);
            self.open_rounds.insert(id, reference);
        }
        if let Some(reference) = reference {
            self.live_triggers.insert(reference);
            if let Some(view) = self.trigger_view(reference, event.at_us) {
                view.rounds += 1;
                view.updated_at_us = event.at_us;
            }
        }
        if let Some(view) = self.round_event(event) {
            view.started_us = Some(event.at_us);
            view.trigger = reference.map(|reference| reference.label());
            view.target = text(&event.data, "target");
            view.root_round = number(&event.data, "root_round").or(Some(id));
            view.parent_round = number(&event.data, "parent_round");
            view.origin = text(&event.data, "origin");
            view.invocation = number(&event.data, "invocation");
            view.step = text(&event.data, "step");
            view.via = text(&event.data, "via");
        }
    }

    fn round_assembled(&mut self, event: &ObsEvent) {
        if let Some(view) = self.round_event(event) {
            view.assembled_us = Some(event.at_us);
        }
    }

    fn round_first_token(&mut self, event: &ObsEvent) {
        let Some(view) = self.round_event(event) else {
            return;
        };
        view.first_token_us = Some(event.at_us);
        if let Some(started) = view.started_us {
            push_sample(
                &mut self.first_token_samples,
                event.at_us.saturating_sub(started),
                self.config.max_samples,
            );
        }
    }

    fn round_first_action(&mut self, event: &ObsEvent) {
        let Some(view) = self.round_event(event) else {
            return;
        };
        view.first_action_us = Some(event.at_us);
        if let Some(started) = view.started_us {
            push_sample(
                &mut self.first_action_samples,
                event.at_us.saturating_sub(started),
                self.config.max_samples,
            );
        }
    }

    fn round_committed(&mut self, event: &ObsEvent) {
        if let Some(view) = self.round_event(event) {
            view.committed_us = Some(event.at_us);
            if let Some(branch) = text(&event.data, "branch") {
                view.branch = Some(branch);
            }
        }
    }

    fn round_finished(&mut self, event: &ObsEvent) {
        let Some(id) = event.round else {
            return;
        };
        self.close_round(id);
        if let Some(view) = self.round_event(event) {
            view.finished_us = Some(event.at_us);
            view.outcome = text(&event.data, "outcome");
        }
        self.trim_trigger_history();
    }

    fn round_aborted(&mut self, event: &ObsEvent) {
        let Some(id) = event.round else {
            return;
        };
        self.close_round(id);
        let reason = text(&event.data, "reason");
        if let Some(view) = self.round_event(event) {
            view.aborted_us = Some(event.at_us);
            view.abort_reason = reason.clone();
        }
        self.counts.cancellations += 1;
        push_bounded(
            &mut self.cancellations,
            CancellationView {
                at_us: event.at_us,
                scope: "round".to_string(),
                id: id.to_string(),
                reason,
                trigger: event.trigger_ref().map(|reference| reference.label()),
            },
            self.config.max_cancellations,
        );
        self.trim_trigger_history();
    }

    fn effect_event(&mut self, event: &ObsEvent) -> EffectKey {
        let id = number(&event.data, "effect_id");
        let round = event.round;
        let invocation = if round.is_none() {
            number(&event.data, "invocation")
        } else {
            None
        };
        let step = text(&event.data, "step");
        if round.is_none() && invocation.is_none() {
            // An effect event with neither a round nor macro attribution cannot
            // be merged with anything, so it gets its own entry.
            self.counts.effects_without_round += 1;
        }
        let key = match (id, round, invocation) {
            (Some(id), Some(round), _) => EffectKey::Id { round, id },
            (_, None, Some(invocation)) => EffectKey::Macro {
                invocation,
                id,
                step: step.clone(),
            },
            _ => {
                self.anon_effects += 1;
                EffectKey::Anon {
                    ordinal: self.anon_effects,
                }
            }
        };
        if !self.effects.contains_key(&key) {
            while self.effects.len() >= self.config.max_effects {
                let Some(old) = self.effect_order.pop_front() else {
                    break;
                };
                self.effects.remove(&old);
            }
            self.effect_order.push_back(key.clone());
            self.effects.insert(key.clone(), EffectView::default());
        }
        if let Some(view) = self.effects.get_mut(&key) {
            view.key = match &key {
                EffectKey::Id { round, id } => format!("{round}:{id}"),
                EffectKey::Macro { invocation, id, step } => format!(
                    "macro:{invocation}:{}:{}",
                    id.map_or_else(|| "-".to_owned(), |id| id.to_string()),
                    step.as_deref().unwrap_or("-"),
                ),
                EffectKey::Anon { ordinal } => format!("anon:{ordinal}"),
            };
            view.effect_id = id;
            view.round = round;
            let default_origin = if invocation.is_some() {
                "macro_step"
            } else if round.is_some() {
                "direct"
            } else {
                "unattributed"
            };
            view.origin = text(&event.data, "origin").or_else(|| Some(default_origin.to_owned()));
            view.derived = invocation.is_some()
                || view.origin.as_deref() == Some("macro_step");
            view.root_round = number(&event.data, "root_round").or(round).or(view.root_round);
            view.parent_round = number(&event.data, "parent_round").or(round).or(view.parent_round);
            view.invocation = invocation.or(view.invocation);
            if let Some(step) = step {
                view.step = Some(step);
            }
            if let Some(ticket) = number(&event.data, "step_ticket") {
                view.step_ticket = Some(ticket);
            }
            if let Some(stream) = event.data.get("stream") {
                if let Some(parts) = stream.as_array()
                    && parts.len() == 2
                    && let (Some(kernel), Some(sequence)) = (parts[0].as_u64(), parts[1].as_u64())
                {
                    view.stream = Some(vec![kernel, sequence]);
                }
            }
            if let Some(ticket) = number(&event.data, "ticket") {
                view.ticket = Some(ticket);
            }
            if let Some(reference) = event.trigger_ref() {
                view.trigger = Some(reference.label());
            }
            if let Some(op) = text(&event.data, "op") {
                view.op = Some(op);
            }
        }
        key
    }

    fn count_round_effect(&mut self, event: &ObsEvent) {
        if let Some(id) = event.round {
            if let Some(view) = self.rounds.get_mut(&id) {
                view.direct_effects += 1;
                view.effects += 1;
            }
        } else if let Some(parent) = number(&event.data, "parent_round")
            && event.data.get("invocation").is_some()
            && let Some(view) = self.rounds.get_mut(&parent)
        {
            // Derived effects are aggregated once, on their direct parent.
            view.derived_effects += 1;
            view.effects += 1;
        }
    }

    fn effect_queued(&mut self, event: &ObsEvent) {
        let key = self.effect_event(event);
        self.counts.effects_queued += 1;
        self.count_round_effect(event);
        if let Some(view) = self.effects.get_mut(&key) {
            view.status = "queued".to_string();
            view.queued_us = Some(event.at_us);
        }
    }

    fn effect_dispatched(&mut self, event: &ObsEvent) {
        let key = self.effect_event(event);
        self.counts.effects_dispatched += 1;
        if let Some(view) = self.effects.get_mut(&key) {
            view.status = "dispatched".to_string();
            view.dispatched_us = Some(event.at_us);
        }
    }

    fn effect_applied(&mut self, event: &ObsEvent) {
        let key = self.effect_event(event);
        self.counts.effects_applied += 1;
        let dispatched = self.effects.get(&key).and_then(|view| view.dispatched_us);
        let op = self.effects.get(&key).and_then(|view| view.op.clone());
        if let Some(view) = self.effects.get_mut(&key) {
            view.status = "applied".to_string();
            view.settled_us = Some(event.at_us);
        }
        if let Some(dispatched) = dispatched {
            push_sample(
                &mut self.device_commit_samples,
                event.at_us.saturating_sub(dispatched),
                self.config.max_samples,
            );
        }
        if op.as_deref().is_some_and(is_action_op) {
            self.counts.actions += 1;
        }
    }

    fn effect_rejected(&mut self, event: &ObsEvent) {
        let key = self.effect_event(event);
        self.counts.effects_rejected += 1;
        if let Some(view) = self.effects.get_mut(&key) {
            view.status = "rejected".to_string();
            view.reason = text(&event.data, "reason");
            view.settled_us = Some(event.at_us);
        }
    }

    fn effect_uncertain(&mut self, event: &ObsEvent) {
        let key = self.effect_event(event);
        self.counts.effects_uncertain += 1;
        if let Some(view) = self.effects.get_mut(&key) {
            view.status = "uncertain".to_string();
            view.reason = text(&event.data, "reason");
            view.settled_us = Some(event.at_us);
        }
    }

    fn grant_changed(&mut self, event: &ObsEvent) {
        self.counts.grants += 1;
        push_bounded(
            &mut self.grants,
            GrantView {
                at_us: event.at_us,
                trigger: event.trigger_ref().map(|reference| reference.label()),
                holder: text(&event.data, "holder"),
                verb: text(&event.data, "verb"),
                path: text(&event.data, "path"),
                level: text(&event.data, "level"),
                action: text(&event.data, "action"),
                source: text(&event.data, "source"),
                cascaded: flag(&event.data, "cascaded"),
            },
            self.config.max_grants,
        );
    }

    fn admission_wait(&mut self, event: &ObsEvent) {
        self.counts.admission_waits += 1;
        self.admission.waits += 1;
        let waited = first_number(&event.data, &["waited_us", "wait_us"])
            .or_else(|| number(&event.data, "waited_ms").map(|ms| ms.saturating_mul(1000)));
        if let Some(waited) = waited {
            self.admission.total_wait_us = self.admission.total_wait_us.saturating_add(waited);
            self.admission.max_wait_us = self.admission.max_wait_us.max(waited);
        }
        let reason = text(&event.data, "reason");
        if reason.is_some() {
            self.admission.last_reason = reason.clone();
        }
        push_bounded(
            &mut self.admission_recent,
            AdmissionRecord {
                at_us: event.at_us,
                kind: "wait".to_string(),
                reason,
                waited_us: waited,
                round: event.round,
                trigger: event.trigger_ref().map(|reference| reference.label()),
            },
            self.config.max_admission,
        );
    }

    fn admission_denied(&mut self, event: &ObsEvent) {
        self.counts.admission_denied += 1;
        self.admission.denied += 1;
        let reason = text(&event.data, "reason");
        if reason.is_some() {
            self.admission.last_reason = reason.clone();
        }
        push_bounded(
            &mut self.admission_recent,
            AdmissionRecord {
                at_us: event.at_us,
                kind: "denied".to_string(),
                reason,
                waited_us: None,
                round: event.round,
                trigger: event.trigger_ref().map(|reference| reference.label()),
            },
            self.config.max_admission,
        );
    }

    fn feed(&mut self, data: &Value) -> &mut FeedCounters {
        let name = text(data, "feed").unwrap_or_else(|| "default".to_string());
        let name = if self.feeds.contains_key(&name) || self.feeds.len() < self.config.max_feeds {
            name
        } else {
            "other".to_string()
        };
        self.feeds.entry(name).or_default()
    }

    fn frame_captured(&mut self, event: &ObsEvent) {
        let at_us = event.at_us;
        let feed = self.feed(&event.data);
        feed.captured += 1;
        feed.first_us = Some(feed.first_us.map_or(at_us, |first| first.min(at_us)));
        feed.last_us = Some(feed.last_us.map_or(at_us, |last| last.max(at_us)));
    }

    fn frame_counted(&mut self, event: &ObsEvent, which: FrameCount) {
        let count = number(&event.data, "count").unwrap_or(1);
        let reason = text(&event.data, "reason");
        if which == FrameCount::Dropped && reason.is_some() {
            self.frame_drop_reason = reason.clone();
        }
        let feed = self.feed(&event.data);
        match which {
            FrameCount::Dropped => {
                feed.dropped = feed.dropped.saturating_add(count);
                if reason.is_some() {
                    feed.drop_reason = reason;
                }
            }
            FrameCount::Selected => feed.selected = feed.selected.saturating_add(count),
            FrameCount::Missing => feed.missing = feed.missing.saturating_add(count),
        }
    }

    /// Resolve or open the queue entry an event belongs to.
    ///
    /// `program.enqueued` always opens a new entry. The other kinds resolve to
    /// the oldest entry of the same identity that is still in the state they
    /// move out of, so concurrent entries of one function never merge.
    fn program_entry(&mut self, event: &ObsEvent, from: Option<&str>) -> String {
        let program = text(&event.data, "program").unwrap_or_else(|| "?".to_string());
        let function = text(&event.data, "function").unwrap_or_else(|| "?".to_string());
        let instance = text(&event.data, "instance")
            .or_else(|| number(&event.data, "instance").map(|value| value.to_string()));
        let base = format!("{program}::{function}");
        let identity = match &instance {
            Some(instance) => format!("{base}#{instance}"),
            None => match event.round {
                Some(round) => format!("{base}@{round}"),
                None => base,
            },
        };
        let existing = from.and_then(|state| {
            let find = |wanted: Option<&str>| {
                self.program_order.iter().find(|key| {
                    self.programs.get(*key).is_some_and(|view| {
                        view.key == identity && wanted.is_none_or(|wanted| view.state == wanted)
                    })
                })
            };
            find(Some(state)).or_else(|| find(None)).cloned()
        });
        let key = match existing {
            Some(key) => key,
            None => {
                self.program_seq += 1;
                format!("{identity}#{}", self.program_seq)
            }
        };
        if !self.programs.contains_key(&key) {
            while self.programs.len() >= self.config.max_programs {
                let Some(old) = self.program_order.pop_front() else {
                    break;
                };
                self.programs.remove(&old);
            }
            self.program_order.push_back(key.clone());
            self.programs.insert(
                key.clone(),
                ProgramView {
                    key: identity,
                    program,
                    function,
                    instance: instance.clone(),
                    ..ProgramView::default()
                },
            );
        }
        if let Some(view) = self.programs.get_mut(&key) {
            if instance.is_some() {
                view.instance = instance;
            }
            if let Some(round) = event.round {
                view.round = Some(round);
            }
            if let Some(reference) = event.trigger_ref() {
                view.trigger = Some(reference.label());
            }
        }
        key
    }

    fn retire_program(&mut self, key: &str) {
        if let Some(view) = self.programs.remove(key) {
            if let Some(position) = self.program_order.iter().position(|open| open == key) {
                self.program_order.remove(position);
            }
            push_bounded(&mut self.program_recent, view, self.config.max_programs);
        }
    }

    fn program_enqueued(&mut self, event: &ObsEvent) {
        let key = self.program_entry(event, None);
        self.counts.programs_enqueued += 1;
        if let Some(view) = self.programs.get_mut(&key) {
            view.state = "enqueued".to_string();
            view.enqueued_us = Some(event.at_us);
            view.started_us = None;
            view.finished_us = None;
            view.status = None;
            view.reason = None;
        }
    }

    fn program_started(&mut self, event: &ObsEvent) {
        let key = self.program_entry(event, Some("enqueued"));
        self.counts.programs_started += 1;
        if let Some(view) = self.programs.get_mut(&key) {
            view.state = "running".to_string();
            view.started_us = Some(event.at_us);
        }
    }

    fn program_finished(&mut self, event: &ObsEvent) {
        let key = self.program_entry(event, Some("running"));
        self.counts.programs_finished += 1;
        if let Some(view) = self.programs.get_mut(&key) {
            view.state = "finished".to_string();
            view.status = text(&event.data, "status");
            view.finished_us = Some(event.at_us);
        }
        self.retire_program(&key);
    }

    fn program_cancelled(&mut self, event: &ObsEvent) {
        let key = self.program_entry(event, Some("running"));
        self.counts.programs_cancelled += 1;
        let reason = text(&event.data, "reason");
        let id = self
            .programs
            .get(&key)
            .map(|view| view.key.clone())
            .unwrap_or_else(|| key.clone());
        if let Some(view) = self.programs.get_mut(&key) {
            view.state = "cancelled".to_string();
            view.reason = reason.clone();
            view.finished_us = Some(event.at_us);
        }
        self.counts.cancellations += 1;
        push_bounded(
            &mut self.cancellations,
            CancellationView {
                at_us: event.at_us,
                scope: "program".to_string(),
                id,
                reason,
                trigger: event.trigger_ref().map(|reference| reference.label()),
            },
            self.config.max_cancellations,
        );
        self.retire_program(&key);
    }

    fn estop(&mut self, event: &ObsEvent) {
        self.counts.estops += 1;
        self.estop.count += 1;
        self.estop.last_at_us = Some(event.at_us);
        self.estop.last_reason = text(&event.data, "reason");
        self.estop.last_source = text(&event.data, "source");
    }

    fn frame_stats(&self) -> FrameStats {
        let mut stats = FrameStats {
            last_drop_reason: self.frame_drop_reason.clone(),
            ..FrameStats::default()
        };
        for (name, counters) in &self.feeds {
            let fps = actual_fps(counters.captured, counters.first_us, counters.last_us);
            stats.captured += counters.captured;
            stats.dropped += counters.dropped;
            stats.selected += counters.selected;
            stats.missing += counters.missing;
            stats.actual_fps += fps;
            stats.feeds.push(FeedView {
                feed: name.clone(),
                captured: counters.captured,
                dropped: counters.dropped,
                selected: counters.selected,
                missing: counters.missing,
                first_us: counters.first_us,
                last_us: counters.last_us,
                actual_fps: fps,
                drop_reason: counters.drop_reason.clone(),
            });
        }
        stats
    }

    fn program_stats(&self) -> ProgramStats {
        // Insertion order first, then a stable sort by identity, so entries
        // that share an identity keep their queue order.
        let mut active: Vec<ProgramView> = self
            .program_order
            .iter()
            .filter_map(|key| self.programs.get(key).cloned())
            .collect();
        active.sort_by(|left, right| left.key.cmp(&right.key));
        ProgramStats {
            queue_depth: active
                .iter()
                .filter(|view| view.state == "enqueued")
                .count() as u64,
            running: active
                .iter()
                .filter(|view| view.state == "running")
                .count() as u64,
            active,
            recent: self.program_recent.iter().cloned().collect(),
        }
    }

    /// Summary metrics over the retained sample window.
    pub fn metrics(&self) -> Metrics {
        let wall_us = self.wall_us();
        let actions = self.counts.actions;
        let rounds = self.counts.rounds;
        let (action_rate_per_s, decision_rate_per_s) = if wall_us > 0 {
            (
                actions as f64 * 1_000_000.0 / wall_us as f64,
                rounds as f64 * 1_000_000.0 / wall_us as f64,
            )
        } else {
            (0.0, 0.0)
        };
        Metrics {
            actions,
            rounds,
            wall_us,
            action_rate_per_s,
            decision_rate_per_s,
            latency_us: LatencySeries {
                first_token: latency_stats(&self.first_token_samples),
                first_action: latency_stats(&self.first_action_samples),
                device_commit: latency_stats(&self.device_commit_samples),
            },
        }
    }

    /// Everything the panel renders.
    pub fn summary(&self) -> Summary {
        self.summary_with_dropped(0)
    }

    /// Same as `summary`, with the bus eviction counter filled in.
    pub fn summary_with_dropped(&self, dropped: u64) -> Summary {
        let mut inflight: HashMap<TriggerRef, u64> = HashMap::new();
        for reference in self.open_rounds.values().flatten() {
            *inflight.entry(*reference).or_insert(0) += 1;
        }
        let mut triggers: Vec<TriggerView> = self
            .triggers
            .iter()
            .map(|(reference, view)| {
                let mut view = view.clone();
                view.inflight = inflight.get(reference).copied().unwrap_or(0);
                view
            })
            .collect();
        triggers.sort_by(|left, right| {
            (left.slot, left.generation, left.kernel).cmp(&(right.slot, right.generation, right.kernel))
        });
        let mut counts = self.counts;
        counts.triggers = self.triggers.len() as u64;
        Summary {
            seq: self.seq,
            at_us: self.last_at_us,
            first_at_us: self.first_at_us,
            last_at_us: self.last_at_us,
            wall_us: self.wall_us(),
            dropped,
            gaps: self.gaps,
            counts,
            triggers,
            rounds: self
                .round_order
                .iter()
                .filter_map(|id| self.rounds.get(id).cloned())
                .collect(),
            effects: self
                .effect_order
                .iter()
                .filter_map(|key| self.effects.get(key).cloned())
                .collect(),
            grants: self.grants.iter().cloned().collect(),
            config_changes: self.config_changes.iter().cloned().collect(),
            admission: AdmissionView {
                waits: self.admission.waits,
                denied: self.admission.denied,
                total_wait_us: self.admission.total_wait_us,
                max_wait_us: self.admission.max_wait_us,
                last_reason: self.admission.last_reason.clone(),
                recent: self.admission_recent.iter().cloned().collect(),
            },
            frames: self.frame_stats(),
            programs: self.program_stats(),
            cancellations: self.cancellations.iter().cloned().collect(),
            estop: self.estop.clone(),
            metrics: self.metrics(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameCount {
    Dropped,
    Selected,
    Missing,
}

/// Effects that count as a successful operation in the action rate.
fn is_action_op(op: &str) -> bool {
    matches!(op, "click" | "dblclick" | "fill")
}

/// Finished generations are evicted before still-active ones.
fn trigger_is_terminal(view: &TriggerView) -> bool {
    view.finish_reason.is_some()
        || view
            .status
            .as_deref()
            .is_some_and(trigger_status_is_terminal)
}

fn trigger_status_is_terminal(status: &str) -> bool {
    matches!(
        status,
        "finished" | "failed" | "stopped" | "cancelled" | "revoked"
    )
}

fn trigger_labels(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str)
        .take(32).map(str::to_owned).collect()
}

fn first_number(data: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| number(data, key))
}

fn flag(data: &Value, key: &str) -> bool {
    data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, max: usize) {
    while queue.len() >= max.max(1) {
        queue.pop_front();
    }
    queue.push_back(item);
}

fn push_sample(queue: &mut VecDeque<u64>, value: u64, max: usize) {
    push_bounded(queue, value, max);
}

/// Mean capture rate over the observed span: `(captured - 1)` intervals
/// between the first and the last captured frame.
fn actual_fps(captured: u64, first_us: Option<u64>, last_us: Option<u64>) -> f64 {
    match (first_us, last_us) {
        (Some(first), Some(last)) if captured >= 2 && last > first => {
            (captured - 1) as f64 * 1_000_000.0 / (last - first) as f64
        }
        _ => 0.0,
    }
}

fn latency_stats(samples: &VecDeque<u64>) -> LatencyStats {
    let mut sorted: Vec<u64> = samples.iter().copied().collect();
    sorted.sort_unstable();
    LatencyStats {
        count: sorted.len() as u64,
        min: sorted.first().copied(),
        p50: percentile(&sorted, 50),
        p90: percentile(&sorted, 90),
        p99: percentile(&sorted, 99),
        max: sorted.last().copied(),
    }
}
