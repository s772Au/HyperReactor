//! Round lifecycle: one table of in-flight rounds, shared by model rounds and
//! program rounds (ARCHITECTURE I3).
//!
//! A round is created by the scheduler (`begin`), runs through
//! `Preparing → Executing → Draining → Committing`, and ends as `Finished` or
//! `Aborted`. It owns the turn the kernel issued, the configuration snapshot
//! the turn was emitted with, a cancellation token, the latency timeline and
//! the effect ledger. Nothing here talks to a device or a model.
use crate::{
    Handle, Turn,
    contract::{ConfigVersion, TriggerConfig},
    programs::Cancellation,
    timing::RoundTimeline,
    tools::Stream,
    triggers::Target,
};
use std::{collections::BTreeMap, sync::Arc};

/// Where a child round came from inside a macro step. The macro itself has no
/// round of its own; `parent_round` is the round that invoked the step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroOrigin {
    pub invocation: u64,
    pub step: String,
    /// `program` or `signal`.
    pub kind: &'static str,
}

/// Applied by `Host::begin_round` to the child turn a macro step produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundOriginHint {
    pub root_round: RoundId,
    pub parent_round: RoundId,
    pub macro_origin: MacroOrigin,
}

/// Identifier of one round, unique within a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RoundId(u64);

impl RoundId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// What executes the round. Only the "execute" stage differs (ARCHITECTURE I3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind {
    /// A model round; T05 drives it.
    Model,
    /// A program round: an in-process or managed program, or a named entry.
    Program,
    /// A Kernel Program round: the host itself runs one builtin.
    Kernel,
    /// A direct macro round: the host invokes one published macro and waits
    /// for its outcome; it creates no model round of its own.
    Macro,
}

impl RoundKind {
    /// The value of the `target` field of `round.started`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "llm",
            Self::Program => "program",
            Self::Kernel => "program",
            Self::Macro => "macro",
        }
    }
}

/// Stage of one round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Inputs are being assembled.
    Preparing,
    /// The target is running.
    Executing,
    /// The target is done; queued effects are still reaching the device.
    Draining,
    /// The branch is being committed.
    Committing,
    /// The round ended normally.
    Finished,
    /// The round ended without a commit: failure, cancellation or estop.
    Aborted,
}

/// Counters of the effects one round queued, dispatched and settled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EffectLedger {
    pub queued: u64,
    pub dispatched: u64,
    pub applied: u64,
    pub rejected: u64,
    pub uncertain: u64,
}

impl EffectLedger {
    /// Audit snapshot carried by `round.committed` / `round.aborted`.
    /// These are this round's own counters, taken after dispatch/settlement
    /// updates; they do not include sibling rounds' effects.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "queued": self.queued,
            "dispatched": self.dispatched,
            "applied": self.applied,
            "rejected": self.rejected,
            "uncertain": self.uncertain,
        })
    }

    /// Add the additive `effect_ledger` object to an event payload.
    pub fn attach_to(&self, data: &mut serde_json::Value) {
        let Some(target) = data.as_object_mut() else { return; };
        target.insert("effect_ledger".to_owned(), self.to_json());
    }

    /// Effects that reached a terminal state.
    pub fn settled(&self) -> u64 {
        self.applied + self.rejected + self.uncertain
    }

    /// Whether every dispatched effect has been settled.
    pub fn drained(&self) -> bool {
        self.settled() >= self.dispatched
    }
}

/// A direct Functions call awaiting stream collection. A device receipt can
/// distinguish rejection from uncertainty even when both fail in the kernel.
#[derive(Debug)]
pub(super) struct FunctionEffect {
    pub call_id: String,
    pub device: Option<crate::checkpoint::DeviceOutcome>,
}

/// Evidence actually adopted by one successful managed auto-attach.
/// These are the values merged into the live `Turn` (all three already take
/// the minimum against prior evidence); keeping the adopted triple separate
/// lets the host mirror the same facts onto the owning round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedInputEvidence {
    /// Oldest capture anchor used by the invocation.
    pub oldest_us: u64,
    /// Earliest hard capture-age deadline adopted from this input (or prior ones).
    pub deadline_us: u64,
    /// Earliest issuance generation adopted; zero is a valid generation.
    pub generation: u64,
}

/// Merge an adopted evidence triple into optional round fields. Each field
/// moves only toward the earlier value; `None` means "no evidence yet", not
/// zero, and an existing earlier anchor/deadline/generation is never replaced
/// by a later read. In particular generation 0 stays `Some(0)` and later
/// generations cannot raise it.
fn merge_evidence(
    oldest: Option<u64>,
    deadline: Option<u64>,
    generation: Option<u64>,
    adopted: ManagedInputEvidence,
) -> (Option<u64>, Option<u64>, Option<u64>) {
    let min = |old: Option<u64>, new: u64| Some(old.map_or(new, |known| known.min(new)));
    (
        min(oldest, adopted.oldest_us),
        min(deadline, adopted.deadline_us),
        min(generation, adopted.generation),
    )
}

/// One in-flight round.
#[derive(Debug)]
pub struct RoundState {
    #[cfg(feature = "sqlite")]
    pub(super) context_read: Option<Box<crate::archive_host::ContextRead>>,
    pub id: RoundId,
    /// The Trigger instance that emitted the round.
    pub source: Handle,
    pub kind: RoundKind,
    pub target: Target,
    pub phase: Phase,
    /// Configuration snapshot the round was emitted with. An edit never
    /// changes what an in-flight round reads.
    pub config: Option<Arc<TriggerConfig>>,
    pub version: ConfigVersion,
    /// Host-owned token. Cancelling it stops the round's own worker; the
    /// kernel's own token is linked into it, so a revocation reaches the
    /// worker too.
    pub cancel: Cancellation,
    /// Token the host cancels on estop.
    pub host_cancel: Cancellation,
    pub timeline: RoundTimeline,
    pub ledger: EffectLedger,
    /// Stable queued effect id of each kernel call, keyed by (stream, kernel
    /// call id). The id is assigned once when the effect is queued and never
    /// reused when this round opens a second stream.
    pub effect_ids: Vec<(Stream, u32, u64)>,
    /// Provider calls on the current stream, keyed by stable round effect id.
    pub(super) function_effects: BTreeMap<u64, FunctionEffect>,
    /// Monotonic microseconds the scheduler emitted the round at.
    pub fired_us: u64,
    /// The scheduled opportunity/arrival this round serves. Validity anchors here.
    pub opportunity_us: u64,
    /// Oldest observation timestamp actually used by this round, when one exists.
    pub evidence_us: Option<u64>,
    /// Earliest hard age deadline of an observation used by this round.
    pub evidence_deadline_us: Option<u64>,
    /// Scene generation of the latest successful frame read, or of the
    /// evidence a delegated frame invocation inherited at dispatch. A moved
    /// generation invalidates new inputs based on that old evidence.
    pub(super) evidence_generation: Option<u64>,
    pub started_us: u64,
    /// The timer deadline this round was emitted for, when the scheduler
    /// started it from a timer. Pre-roll prepared its blocks for that instant;
    /// a round that an event or a call started has none.
    pub deadline_us: Option<u64>,
    /// The capture blocks pre-roll handed to this round. They belong to this
    /// round alone: a block prepared for another Trigger, another
    /// configuration version or another deadline is never read here.
    pub prepared: crate::host::assembly::PreparedInputs,
    /// Per-feed media accounting of this round: planned positions, filled
    /// positions, unique frames, completeness, ages, ready-store hits and
    /// encodes done after the trigger fired.
    pub media: Vec<MediaFeedReport>,
    /// The ephemeral view this model round was dispatched with, if any. Set
    /// once from the Trigger's reservation at dispatch; the round never reads
    /// a view armed later while it is in flight.
    pub view: Option<crate::host::view::RoundView>,
    /// The turn the kernel issued, while the host still owns it. A managed
    /// program owns its turn from the moment it is dispatched.
    pub turn: Option<Turn>,
    /// Stream of the kernel job round this round opened, when it has one.
    pub stream: Option<Stream>,
    /// Local kernel effect streams opened by a program round (a round may own
    /// several; used for ledger and event attribution, not device policy).
    pub effect_streams: Vec<(Stream, u64)>,
    /// Text chunks the target produced. Never executed, only reported.
    pub text: Vec<String>,
    /// This invocation can no longer publish to an evicted Program block.
    pub(super) program_output_evicted: bool,
    /// The target asked to renew its source Trigger.
    pub renew: bool,
    /// Why the round was aborted, once it is.
    pub aborted: Option<String>,
    /// `target.exclusive_instance` of the configuration snapshot.
    pub exclusive: bool,
    /// Which program runner owns the round, when one does.
    pub runner: Option<usize>,
    /// Top-level round of the chain that produced this one; a root names itself.
    pub root_round: RoundId,
    /// Direct parent round. `None` for a scheduler or direct top-level round.
    pub parent_round: Option<RoundId>,
    /// Set when a macro step spawned this round (program call or signal).
    pub macro_origin: Option<MacroOrigin>,
    /// Bounded transcript payload of a trusted local voice Query that started
    /// this round. Data only; cleared with the round and never persisted.
    pub voice_payload: Option<crate::voice::VoicePayload>,
    pub(super) text_reply: Option<Box<super::model_text::Pending>>,
    /// Host-issued watcher reference. No pixel buffer is pinned by a round.
    pub(super) change_sample: Option<super::change_watch::ChangeSample>,
    /// EventBus sequence observed in `Host::begin_round` before this round's
    /// first event (`RoundStarted`) is emitted. A model round starts its event
    /// cursor here: earlier history belongs to other rounds and can never match
    /// this round id, while every event emitted from `RoundStarted` onward is
    /// retained for `sync_timeline`.
    pub bus_start_seq: u64,
}

/// What one capture feed contributed to a round, in enough detail to tell an
/// available block from a complete window (W4.4 / M7).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaFeedReport {
    pub feed: u32,
    /// `latest`, `at_ms`, `range_ms` or `preroll_ms`.
    pub window: String,
    /// Positions the window asked for.
    pub planned: usize,
    /// Positions that got a frame.
    pub filled: usize,
    /// Distinct frames that were selected.
    pub unique: usize,
    /// Every position got a frame, nothing was missing or truncated.
    pub complete: bool,
    /// Filled positions served by a frame that also served another position.
    pub duplicates: usize,
    pub missing: usize,
    pub truncated: bool,
    /// The anchor the feed was sampled at (deadline or firing instant).
    pub anchor_us: u64,
    /// The host instant at which the block was delivered.
    pub now_us: u64,
    pub frame_ids: Vec<u64>,
    pub frame_times_us: Vec<u64>,
    /// Signed distance of each frame from the anchor, microseconds.
    pub frame_offsets_us: Vec<i64>,
    /// Frame age at delivery (now - capture), newest and oldest.
    pub newest_age_us: Option<u64>,
    pub oldest_age_us: Option<u64>,
    /// Images served by a ready block without an encode on the host thread.
    pub ready_hits: usize,
    /// Images encoded on the host thread after the trigger fired.
    pub post_trigger_encodes: usize,
    /// Formats that could not be produced and their reasons.
    pub skipped_formats: Vec<(String, String)>,
    /// True when the images came from the test/bench staging seam
    /// (Host::prepared_mut) instead of a captured window.
    pub staged: bool,
}

impl MediaFeedReport {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "feed": self.feed,
            "window": self.window,
            "planned": self.planned,
            "filled": self.filled,
            "unique": self.unique,
            "complete": self.complete,
            "duplicates": self.duplicates,
            "missing": self.missing,
            "truncated": self.truncated,
            "anchor_us": self.anchor_us,
            "now_us": self.now_us,
            "frame_ids": self.frame_ids,
            "frame_times_us": self.frame_times_us,
            "frame_offsets_us": self.frame_offsets_us,
            "newest_age_us": self.newest_age_us,
            "oldest_age_us": self.oldest_age_us,
            "ready_hits": self.ready_hits,
            "post_trigger_encodes": self.post_trigger_encodes,
            "skipped_formats": self.skipped_formats,
            "staged": self.staged,
        })
    }
}

impl RoundState {
    /// Validity deadline anchored at min(opportunity, oldest used evidence).
    pub fn validity_deadline_us(&self) -> Option<u64> {
        let anchor = self.opportunity_us.min(self.evidence_us.unwrap_or(self.opportunity_us));
        self.config
            .as_ref()?
            .validity
            .max_age_ms
            .map(|ms| anchor.saturating_add(ms.saturating_mul(1_000)))
    }

    /// The single hard action-start gate: validity and evidence age both hold.
    pub fn action_deadline_us(&self) -> Option<u64> {
        match (self.validity_deadline_us(), self.evidence_deadline_us) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Mirror a successful managed auto-attach onto the host-owned round.
    /// The live Turn remains the final gate; this record makes the same
    /// earliest anchor/deadline/generation visible to `action_deadline_us`,
    /// `next_wake_us` and stale-effect settlement. Repeated inputs only tighten.
    pub fn merge_managed_evidence(&mut self, adopted: ManagedInputEvidence) {
        let (oldest, deadline, generation) = merge_evidence(
            self.evidence_us,
            self.evidence_deadline_us,
            self.evidence_generation,
            adopted,
        );
        self.evidence_us = oldest;
        self.evidence_deadline_us = deadline;
        self.evidence_generation = generation;
    }

    /// Record the stable queued effect id for one kernel call on one stream.
    pub fn bind_effect_id(&mut self, stream: Stream, call: u32, effect_id: u64) {
        self.effect_ids.push((stream, call, effect_id));
    }

    /// Direct effects only. A macro's child steps have their own events.
    pub fn attach_audit_effect_ledger(&self, data: &mut serde_json::Value) {
        self.audit_effect_ledger().attach_to(data);
    }

    /// Program streams count accepted requests directly. Model and Kernel
    /// calls bind stable effect IDs. Keep recovery bookkeeping independent.
    pub fn audit_effect_ledger(&self) -> EffectLedger {
        let mut ledger = self.ledger;
        ledger.queued = ledger.queued.max(self.effect_ids.len() as u64);
        ledger
    }

    /// Register one local kernel effect stream owned by this program round.
    pub fn bind_effect_stream(&mut self, stream: Stream, effect_id: u64) {
        if let Some(entry) = self.effect_streams.iter_mut().find(|(known, _)| *known == stream) {
            entry.1 = effect_id;
        } else {
            self.effect_streams.push((stream, effect_id));
        }
    }

    /// Stable program-call effect id bound to one local stream, for effect
    /// event attribution so queued/dispatched/applied join on the same id.
    pub fn local_effect_id(&self, stream: Stream) -> Option<u64> {
        self.effect_streams.iter().find(|(known, _)| *known == stream).map(|(_, id)| *id)
    }

    /// The stable queued effect id of a kernel call, if this round queued it.
    pub fn effect_id_for(&self, stream: Stream, call: u32) -> Option<u64> {
        self.effect_ids
            .iter()
            .find(|(known_stream, known_call, _)| *known_stream == stream && *known_call == call)
            .map(|(_, _, effect_id)| *effect_id)
    }

    fn write_attribution(&self, target: &mut serde_json::Map<String, serde_json::Value>) {
        if !target.contains_key("origin") {
            let origin = if self.macro_origin.is_some() {
                "macro_step"
            } else {
                "direct"
            };
            target.insert("origin".to_owned(), serde_json::Value::String(origin.to_owned()));
        }
        if !target.contains_key("root_round") {
            target.insert(
                "root_round".to_owned(),
                serde_json::json!(self.root_round.get()),
            );
        }
        if !target.contains_key("parent_round") {
            target.insert(
                "parent_round".to_owned(),
                serde_json::json!(self.parent_round.map(RoundId::get)),
            );
        }
        if let Some(origin) = &self.macro_origin {
            if !target.contains_key("invocation") {
                target.insert("invocation".to_owned(), serde_json::json!(origin.invocation));
            }
            if !target.contains_key("step") {
                target.insert(
                    "step".to_owned(),
                    serde_json::Value::String(origin.step.clone()),
                );
            }
            if !target.contains_key("via") {
                target.insert(
                    "via".to_owned(),
                    serde_json::Value::String(origin.kind.to_owned()),
                );
            }
        }
    }

    /// Attribution fields every round event may carry. A root round has
    /// `root_round == round`, `parent_round == null` and `origin == "direct"`;
    /// a macro child names its parent round, invocation and step.
    pub fn attribution_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        self.write_attribution(&mut map);
        serde_json::Value::Object(map)
    }

    /// Merge [`Self::attribution_json`] into an event payload without replacing
    /// fields the event already carries.
    pub fn attach_attribution(&self, data: &mut serde_json::Value) {
        let Some(target) = data.as_object_mut() else {
            return;
        };
        self.write_attribution(target);
    }

    /// Whether the round still has to be returned to the kernel by the host.
    pub fn owns_turn(&self) -> bool {
        self.turn.is_some()
    }

    /// Whether the round is over.
    pub fn ended(&self) -> bool {
        matches!(self.phase, Phase::Finished | Phase::Aborted)
    }
}

/// Every in-flight round of one host.
#[derive(Debug, Default)]
pub struct RoundTable {
    rounds: Vec<RoundState>,
    next: u64,
}

impl RoundTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start tracking a round the scheduler emitted. The host keeps the turn
    /// until the round ends.
    pub fn begin(&mut self, turn: Turn, now: u64) -> RoundId {
        self.next = self.next.saturating_add(1);
        let id = RoundId(self.next);
        let host_cancel = Cancellation::default();
        let cancel = Cancellation::linked(
            [turn.cancellation(), Some(host_cancel.clone())]
                .into_iter()
                .flatten(),
        );
        let target = turn.target();
        let kind = match target {
            Target::Llm => RoundKind::Model,
            Target::Kernel(_) => RoundKind::Kernel,
            Target::Program(_) | Target::Function(_) => RoundKind::Program,
            Target::Macro { .. } => RoundKind::Macro,
        };
        let config = turn.config().cloned();
        let version = config
            .as_ref()
            .map_or(ConfigVersion::FIRST, |_| ConfigVersion::FIRST);
        let exclusive = config
            .as_ref()
            .is_some_and(|c| c.target.exclusive_instance);
        let state = RoundState {
            #[cfg(feature = "sqlite")]
            context_read: None,
            id,
            source: turn.source(),
            kind,
            target,
            phase: Phase::Preparing,
            config,
            version,
            cancel,
            host_cancel,
            timeline: RoundTimeline {
                sent_us: None,
                ..RoundTimeline::default()
            },
            ledger: EffectLedger::default(),
            effect_ids: Vec::new(),
            function_effects: BTreeMap::new(),
            fired_us: turn.fired_us(),
            opportunity_us: turn.opportunity_us(),
            evidence_us: None,
            evidence_deadline_us: None,
            evidence_generation: None,
            started_us: now,
            deadline_us: None,
            prepared: crate::host::assembly::PreparedInputs::new(),
            media: Vec::new(),
            view: None,
            turn: Some(turn),
            stream: None,
            effect_streams: Vec::new(),
            text: Vec::new(),
            program_output_evicted: false,
            renew: false,
            aborted: None,
            exclusive,
            runner: None,
            root_round: id,
            parent_round: None,
            macro_origin: None,
            voice_payload: None,
            text_reply: None,
            change_sample: None,
            bus_start_seq: 0,
        };
        self.rounds.push(state);
        id
    }

    pub fn get(&self, id: RoundId) -> Option<&RoundState> {
        let index = self.rounds.binary_search_by_key(&id, |r| r.id).ok()?;
        Some(&self.rounds[index])
    }

    pub fn get_mut(&mut self, id: RoundId) -> Option<&mut RoundState> {
        let index = self.rounds.binary_search_by_key(&id, |r| r.id).ok()?;
        Some(&mut self.rounds[index])
    }

    /// The round that opened this kernel stream.
    pub fn by_stream(&self, stream: Stream) -> Option<RoundId> {
        self.rounds
            .iter()
            .find(|r| r.stream == Some(stream))
            .map(|r| r.id)
    }

    /// Ledger/event attribution for any effect stream owned by a round,
    /// including program local effect streams. Device policy uses `by_stream`.
    /// The program runner registers input ownership separately at submission.
    pub fn effect_round(&self, stream: Stream) -> Option<RoundId> {
        let mut fallback = None;
        for r in &self.rounds {
            if r.stream == Some(stream) {
                return Some(r.id);
            }
            if fallback.is_none() && r.effect_streams.iter().any(|(known, _)| *known == stream) {
                fallback = Some(r.id);
            }
        }
        fallback
    }

    pub fn iter(&self) -> impl Iterator<Item = &RoundState> {
        self.rounds.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut RoundState> {
        self.rounds.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.rounds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rounds.is_empty()
    }

    /// Rounds the host still has to return to the kernel.
    pub fn owned_turns(&self) -> usize {
        self.rounds.iter().filter(|r| r.turn.is_some()).count()
    }

    /// Cancel the host token of every round. Used by estop.
    pub fn cancel_all(&self) {
        for round in &self.rounds {
            round.host_cancel.cancel();
        }
    }

    /// Take the turn of a round out of the table, for a runner that owns it.
    pub fn take_turn(&mut self, id: RoundId) -> Option<Turn> {
        self.get_mut(id).and_then(|r| r.turn.take())
    }

    /// Stop tracking a round and return its final state.
    pub fn remove(&mut self, id: RoundId) -> Option<RoundState> {
        let index = self.rounds.binary_search_by_key(&id, |r| r.id).ok()?;
        Some(self.rounds.remove(index))
    }
}

#[cfg(test)]
mod managed_evidence_merge_tests {
    use super::*;

    const T: u64 = 10_000;

    fn adopted(oldest_us: u64, deadline_us: u64, generation: u64) -> ManagedInputEvidence {
        ManagedInputEvidence { oldest_us, deadline_us, generation }
    }

    #[test]
    fn empty_round_takes_the_whole_adopted_triple_including_valid_generation_zero() {
        let expected = (Some(T), Some(T + 400), Some(0));
        assert_eq!(merge_evidence(None, None, None, adopted(T, T + 400, 0)), expected);
        assert_eq!(
            merge_evidence(None, None, None, adopted(T + 10, T + 300, 2)),
            (Some(T + 10), Some(T + 300), Some(2))
        );
    }

    #[test]
    fn earlier_anchor_is_never_overwritten_by_a_later_read() {
        let existing = (Some(T), Some(T + 100), Some(1));
        let later = adopted(T + 20, T + 80, 2);
        // The anchor stays T while the independently shorter deadline and the
        // old generation both win (generation is never upgraded).
        assert_eq!(merge_evidence(existing.0, existing.1, existing.2, later), (Some(T), Some(T + 80), Some(1)));
    }

    #[test]
    fn old_generation_with_a_new_shorter_deadline_stays_old() {
        let existing = (Some(T), Some(T + 400), Some(1));
        let later = adopted(T + 50, T + 100, 2);
        assert_eq!(merge_evidence(existing.0, existing.1, existing.2, later), (Some(T), Some(T + 100), Some(1)));
        let later_only = adopted(T + 50, T + 50, 3);
        assert_eq!(merge_evidence(existing.0, existing.1, existing.2, later_only), (Some(T), Some(T + 50), Some(1)));
    }

    #[test]
    fn zero_generation_is_a_real_minimum_not_absence() {
        let zero = (Some(T), Some(T + 400), Some(0));
        // Each field still takes its own minimum: generation 0 remains Some(0)
        // and cannot be raised by 2, while the new shorter deadline T+300
        // independently tightens the old T+400 deadline.
        assert_eq!(
            merge_evidence(zero.0, zero.1, zero.2, adopted(T + 10, T + 300, 2)),
            (Some(T), Some(T + 300), Some(0)),
            "generation zero is not absence: it stays zero while the shorter deadline still tightens"
        );
        assert_eq!(
            merge_evidence(Some(T + 30), Some(T + 90), None, adopted(T + 10, T + 150, 0)),
            (Some(T + 10), Some(T + 90), Some(0))
        );
    }

    #[test]
    fn each_field_only_tightens_independently() {
        assert_eq!(
            merge_evidence(Some(T + 5), Some(T + 500), Some(2), adopted(T + 50, T + 300, 1)),
            (Some(T + 5), Some(T + 300), Some(1))
        );
        assert_eq!(
            merge_evidence(Some(T + 50), None, Some(3), adopted(T + 10, T + 150, 1)),
            (Some(T + 10), Some(T + 150), Some(1))
        );
        assert_eq!(
            merge_evidence(None, Some(T + 100), None, adopted(T + 200, T + 100, 4)),
            (Some(T + 200), Some(T + 100), Some(4))
        );
    }
}
