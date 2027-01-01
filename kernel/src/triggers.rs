//! Host-driven monotonic microsecond clock. No sleeping or program execution on the kernel thread.
//!
//! Two kinds of instance share the slot table. A legacy instance keeps its
//! `ScheduleState`; a contract-configured instance keeps an `Arc<TriggerConfig>`
//! plus [`ConfigRuntime`] and is scheduled by the rules of
//! `docs/ARCHITECTURE.md` section 5.
pub(crate) mod plan;
pub(crate) mod subscriptions;

use crate::{
    Handle, Kernel, Rights, SchedulerModelKey, Slot, State, Turn,
    admission::Attempt,
    contract::{
        Actor, ChangeClass, ConfigEvent, ConfigEventKind, ConfigVersion, FieldChange, FieldPath,
        Snapshot, StateParts, Status, TriggerConfig, TriggerState, Violation,
        compat::{self, Unmapped},
        config::{Edge, Missed, Policy, RenewMode, SourceKind, TargetKind},
        delta::leaves_of,
        field::{self, BudgetImpact},
    },
    entries::Access,
};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

/// Maximum CatchUp debt retained per trigger and accepted by checkpoint restore.
pub(crate) const MAX_CATCH_UP_DEBT: u32 = 65_536;

/// The host maps each ID to a specific compiled revision, never to model-supplied paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Llm,
    Program(u64),
    Function(crate::entries::Function),
    Kernel(crate::entries::Builtin),
    /// A direct macro target: the canonical decimal macro id and an optional
    /// pinned version. The host resolves the published definition and the
    /// caller's live use grant when the scheduled round starts.
    Macro { id: u64, version: Option<u64> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Once {
        at_us: u64,
    },
    Periodic {
        first_us: u64,
        period_us: NonZeroU64,
    },
    Condition {
        cooldown_us: u64,
    },
    Signal,
    External,
}
#[derive(Debug, Clone, Copy)]
pub struct Trigger {
    pub target: Target,
    pub source: Source,
    pub expires_us: u64,
    pub max_fires: NonZeroU32,
    pub policy: Option<crate::programs::Policy>,
}
#[derive(Clone, Copy)]
pub(crate) struct ScheduleState {
    pub config: Trigger,
    pub(crate) region: Option<crate::roi::Roi>,
    matched: bool,
    pub(crate) due: u64,
    pub(crate) remaining: u32,
    last: u64,
}

/// What the host observed. The unnamed `Condition(bool)` and `External` forms
/// are the legacy constructors and only reach a contract instance whose
/// `source.condition.ref` or `source.external.channel` is `*` or empty.
///
/// The named forms own their names, so this type cannot be `Copy`. [`EventRef`]
/// is the copyable view of the same events, and every entry point that takes an
/// event accepts both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Timer,
    Condition(bool),
    ConditionNamed {
        name: String,
        value: bool,
    },
    Signal {
        name: String,
    },
    External,
    ExternalChannel {
        channel: String,
    },
    FrameChange {
        feed: u32,
        frame_seq: u64,
        captured_us: u64,
        reason: crate::change::ChangeReason,
        bboxes: Vec<crate::change::ChangeBox>,
        settled: bool,
        forced: bool,
    },
    Grace,
}

/// A borrowed, `Copy` view of an [`Event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventRef<'a> {
    Timer,
    Condition(bool),
    ConditionNamed {
        name: &'a str,
        value: bool,
    },
    Signal {
        name: &'a str,
    },
    External,
    ExternalChannel {
        channel: &'a str,
    },
    FrameChange {
        feed: u32,
        frame_seq: u64,
        captured_us: u64,
        reason: crate::change::ChangeReason,
        bboxes: &'a [crate::change::ChangeBox],
        settled: bool,
        forced: bool,
    },
    Grace,
}
impl<'a> From<EventRef<'a>> for Event {
    fn from(event: EventRef<'a>) -> Self {
        match event {
            EventRef::Timer => Self::Timer,
            EventRef::Condition(value) => Self::Condition(value),
            EventRef::ConditionNamed { name, value } => Self::ConditionNamed {
                name: name.to_string(),
                value,
            },
            EventRef::Signal { name } => Self::Signal {
                name: name.to_string(),
            },
            EventRef::External => Self::External,
            EventRef::ExternalChannel { channel } => Self::ExternalChannel {
                channel: channel.to_string(),
            },
            EventRef::FrameChange { feed, frame_seq, captured_us, reason, bboxes, settled, forced } => Self::FrameChange {
                feed,
                frame_seq,
                captured_us,
                reason,
                bboxes: bboxes.to_vec(),
                settled,
                forced,
            },
            EventRef::Grace => Self::Grace,
        }
    }
}
impl<'a> From<&'a Event> for EventRef<'a> {
    fn from(event: &'a Event) -> Self {
        match event {
            Event::Timer => Self::Timer,
            Event::Condition(value) => Self::Condition(*value),
            Event::ConditionNamed { name, value } => Self::ConditionNamed { name, value: *value },
            Event::Signal { name } => Self::Signal { name },
            Event::External => Self::External,
            Event::ExternalChannel { channel } => Self::ExternalChannel { channel },
            Event::FrameChange { feed, frame_seq, captured_us, reason, bboxes, settled, forced } => EventRef::FrameChange {
                feed: *feed,
                frame_seq: *frame_seq,
                captured_us: *captured_us,
                reason: *reason,
                bboxes,
                settled: *settled,
                forced: *forced,
            },
            Event::Grace => Self::Grace,
        }
    }
}

/// Scheduler-private state of a contract-configured instance.
#[derive(Default, Clone)]
pub(crate) struct ConfigRuntime {
    /// Next timer slot without jitter.
    pub(crate) base: u64,
    /// Timer slots consumed since the source was armed; seeds the jitter.
    pub(crate) tick: u64,
    /// Last observed value of a condition source.
    pub(crate) matched: Option<bool>,
    /// A condition source accepts no edge before this instant.
    pub(crate) cooldown_until: u64,
    /// Last event the scheduler looked at; time never runs backwards.
    pub(crate) last: u64,
    /// Catch-up rounds still owed.
    pub(crate) owed: u32,
    /// Original due instants of the catch-up rounds still owed, oldest first.
    pub(crate) owed_due: VecDeque<u64>,
    /// A one-shot source has fired.
    pub(crate) spent: bool,
    /// Periodic tick opportunities recorded so far.
    pub(crate) opportunities: u64,
    pub(crate) ticks_skipped: u64,
    pub(crate) ticks_coalesced: u64,
    pub(crate) ticks_admission_refused: u64,
    /// Current due tick already recorded as an opportunity but not settled yet.
    pub(crate) pending_due: Option<u64>,
    /// One coalesced latest tick waiting for its slot/dependency to clear.
    pub(crate) trailing_due: Option<u64>,
    /// The one bounded latest-wins offer for a broadcast Condition/Signal/
    /// External opportunity temporarily blocked by this Trigger's cap or the
    /// shared admission. Never persisted or restored (restart drops it).
    pub(crate) pending_offer: Option<PendingOffer>,
    /// Event-source opportunity ledger (separate from the Periodic tick ledger).
    pub(crate) event_offered: u64,
    pub(crate) event_admitted: u64,
    pub(crate) event_merged: u64,
    pub(crate) event_dropped: u64,
}

/// Observable accounting of one Trigger's periodic opportunities. Every tick
/// is eventually fired, skipped, coalesced, owed or expired; none is silently
/// lost and a coalesced tick is never counted as fired.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickLedger {
    pub opportunities: u64,
    pub fires: u64,
    pub ticks_skipped: u64,
    pub ticks_coalesced: u64,
    pub ticks_admission_refused: u64,
    pub owed_pending: u32,
    pub trailing_pending: bool,
    pub current_pending: bool,
}

/// One additive scheduler-ledger observation. `trigger.tick` on the host bus
/// carries the same JSON shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickEvent {
    pub trigger: Handle,
    pub at_us: u64,
    pub opportunity_us: u64,
    pub outcome: &'static str,
    pub reason: Option<&'static str>,
    pub merged_into: Option<u64>,
}

impl TickEvent {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "opportunity_us": self.opportunity_us,
            "due_us": self.opportunity_us,
            "outcome": self.outcome,
            "reason": self.reason,
            "merged_into": self.merged_into,
        })
    }
}


/// Maximum time a blocked broadcast event opportunity may wait before it is
/// dropped with a visible receipt. One RPM window; validity, when declared,
/// still applies from its original arrival. Not configurable in phase 1.
pub const EVENT_PENDING_MAX_US: u64 = 60_000_000;

/// One scheduler settlement reports at most this many `trigger.tick`
/// observations. Ledger counters and the queued catch-up debt stay exact; the
/// event stream is a deterministic prefix, matching the existing skipped and
/// coalesced stall bound so an extreme late tick cannot emit one event per
/// missed slot.
const MAX_TICK_EVENTS_PER_SETTLEMENT: u64 = 128;

/// A bounded, coalesced, latest-wins opportunity for a Condition/Signal/
/// External Trigger. It never carries a sender or an authorization token, and
/// it is deliberately absent from the checkpoint (a restart drops it).
#[derive(Clone)]
pub(crate) struct PendingOffer {
    pub(crate) event: Event,
    pub(crate) payload: Option<Value>,
    pub(crate) opportunity_us: u64,
    pub(crate) first_refused_us: u64,
    pub(crate) attempts: u32,
    pub(crate) last_reason: &'static str,
    pub(crate) version: u64,
    pub(crate) deadline_us: u64,
    /// Older offers merged into this one while it waited.
    pub(crate) superseded: u32,
}

/// Observable accounting of one Trigger's broadcast event opportunities.
/// Conservation: offered == admitted + merged + dropped + pending.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventLedger {
    pub offered: u64,
    pub admitted: u64,
    pub merged: u64,
    pub dropped: u64,
    pub pending: u32,
    pub pending_since_us: Option<u64>,
    pub pending_superseded: u32,
}

/// Additive `trigger.event` observation for merge/drop receipts (never for a
/// started round; a started round is already covered by trigger.fired and
/// round.timeline without a fake round.aborted).
#[derive(Debug, Clone, PartialEq)]
pub struct EventNotice {
    pub trigger: Handle,
    pub at_us: u64,
    pub opportunity_us: u64,
    pub outcome: &'static str,
    pub source: &'static str,
    pub name: Option<String>,
    pub reason: Option<&'static str>,
    pub waited_us: u64,
    pub attempts: u32,
    pub merged: u32,
    pub merged_into: Option<u64>,
}

impl EventNotice {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "outcome": self.outcome,
            "source": self.source,
            "name": self.name,
            "reason": self.reason,
            "opportunity_us": self.opportunity_us,
            "at_us": self.at_us,
            "waited_us": self.waited_us,
            "attempts": self.attempts,
            "merged": self.merged,
            "merged_into": self.merged_into,
        })
    }
}

/// One sender-signal attempt against one subscribed/directed Handle. Sender
/// paths are not retained as pending in phase 1, so `pending` is explicit 0;
/// `unknown` is used when the kernel cannot attribute a not-started attempt to
/// a precise gate. No attempt is ever folded into "no subscriber".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalAttempt {
    pub handle: Handle,
    pub admitted: bool,
    pub pending: bool,
    pub unknown: bool,
    pub reason: Option<String>,
}

impl SignalAttempt {
    pub fn admitted(handle: Handle) -> Self {
        Self { handle, admitted: true, pending: false, unknown: false, reason: None }
    }
    pub fn refused(handle: Handle, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        let unknown = reason == "unknown";
        Self { handle, admitted: false, pending: false, unknown, reason: Some(reason) }
    }
}

/// Truthful sender-signal outcome. `turns` keeps the existing success API; the
/// per-attempt reasons and counts distinguish no subscriber (attempts empty)
/// from all/partial refused (non-empty attempts with admitted/refused counts).
#[derive(Debug, Default)]
pub struct SignalReport {
    pub turns: Vec<Turn>,
    pub attempts: Vec<SignalAttempt>,
}

impl SignalReport {
    pub fn admitted(&self) -> usize { self.attempts.iter().filter(|a| a.admitted).count() }
    pub fn refused(&self) -> usize { self.attempts.iter().filter(|a| !a.admitted && !a.pending && !a.unknown).count() }
    pub fn pending(&self) -> usize { self.attempts.iter().filter(|a| a.pending).count() }
    pub fn unknown(&self) -> usize { self.attempts.iter().filter(|a| a.unknown).count() }
    pub fn attempts(&self) -> usize { self.attempts.len() }
    pub fn no_subscribers(&self) -> bool { self.attempts.is_empty() }
    /// Machine-readable receipt shared by the model tool and macro diagnostics.
    pub fn receipt(&self, to: &str) -> Value {
        serde_json::json!({
            "signalled": to,
            "delivered": self.admitted() > 0,
            "partial": self.admitted() > 0 && (self.refused() + self.pending() + self.unknown()) > 0,
            "admitted": self.admitted(),
            "refused": self.refused(),
            "pending": self.pending(),
            "unknown": self.unknown(),
            "attempts": self.attempts.iter().map(|a| serde_json::json!({
                "slot": a.handle.slot(),
                "admitted": a.admitted,
                "pending": a.pending,
                "unknown": a.unknown,
                "reason": a.reason,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Identity of a pending-eligible broadcast event.
fn event_identity(event: &Event) -> Option<(&'static str, Option<String>)> {
    match event {
        Event::ConditionNamed { name, .. } => Some(("condition", Some(name.clone()))),
        Event::Condition(_) => Some(("condition", None)),
        Event::Signal { name } => Some(("signal", Some(name.clone()))),
        Event::ExternalChannel { channel } => Some(("external", Some(channel.clone()))),
        Event::External => Some(("external", None)),
        _ => None,
    }
}

fn event_notice(
    h: Handle,
    now: u64,
    outcome: &'static str,
    reason: Option<&'static str>,
    offer: &PendingOffer,
    merged_into: Option<u64>,
) -> EventNotice {
    let (source, name) = event_identity(&offer.event).unwrap_or(("event", None));
    EventNotice {
        trigger: h,
        at_us: now,
        opportunity_us: offer.opportunity_us,
        outcome,
        source,
        name,
        reason,
        waited_us: now.saturating_sub(offer.first_refused_us),
        attempts: offer.attempts,
        merged: offer.superseded,
        merged_into,
    }
}

/// Drop the one pending offer, record it once and queue its visible receipt.
fn drop_pending_slot(
    slot: &mut Slot,
    h: Handle,
    now: u64,
    reason: &'static str,
    notices: &mut VecDeque<EventNotice>,
) -> bool {
    let Some(offer) = slot.runtime.pending_offer.take() else {
        return false;
    };
    slot.runtime.event_dropped = slot.runtime.event_dropped.saturating_add(1);
    notices.push_back(event_notice(h, now, "dropped", Some(reason), &offer, None));
    true
}

/// Supersede the existing pending offer with a newer eligible arrival. The old
/// opportunity is combined (never started) and the returned count is attached
/// to the newer pending offer if it also ends up blocked.
fn merge_pending_slot(
    slot: &mut Slot,
    h: Handle,
    now: u64,
    notices: &mut VecDeque<EventNotice>,
) -> u32 {
    let Some(old) = slot.runtime.pending_offer.take() else {
        return 0;
    };
    slot.runtime.event_merged = slot.runtime.event_merged.saturating_add(1);
    notices.push_back(event_notice(h, now, "merged", None, &old, Some(now)));
    old.superseded.saturating_add(1)
}

/// Record a freshly offered broadcast event that terminates before it can start
/// (expired/halted/target unavailable/clock/start failure). The opportunity was
/// already offered (or is offered here) and is now visibly dropped, so
/// offered == admitted + merged + dropped + pending stays exact.
fn drop_fresh_event_slot(
    slot: &mut Slot,
    h: Handle,
    now: u64,
    event: &Event,
    reason: &'static str,
    notices: &mut VecDeque<EventNotice>,
) {
    slot.runtime.event_offered = slot.runtime.event_offered.saturating_add(1);
    let offer = PendingOffer {
        event: event.clone(),
        payload: None,
        opportunity_us: now,
        first_refused_us: now,
        attempts: 0,
        last_reason: reason,
        version: slot.version.get(),
        deadline_us: slot.event_deadline(now),
        superseded: 0,
    };
    record_dropped_offer(slot, h, now, &offer, reason, notices);
}

fn record_dropped_offer(
    slot: &mut Slot,
    h: Handle,
    now: u64,
    offer: &PendingOffer,
    reason: &'static str,
    notices: &mut VecDeque<EventNotice>,
) {
    slot.runtime.event_dropped = slot.runtime.event_dropped.saturating_add(1);
    notices.push_back(event_notice(h, now, "dropped", Some(reason), offer, None));
}

/// What a checked replacement does to the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Drop a parked replacement; the effective configuration stays.
    Cancel,
    /// Wait for the in-flight rounds to drain.
    Park,
    /// Take effect now.
    Install,
}

/// A node prefix resolved by the Harness belongs to the parked model
/// configuration. The raw configuration API cannot resolve archive nodes.
fn carries_parked_prefix(slot: &Slot, next: &TriggerConfig) -> bool {
    next.target.kind == TargetKind::Llm
        && slot
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.pending_anchor.as_ref())
            .is_some_and(|(text, _, _)| text == &next.context.anchor)
}

/// Why a configuration could not be bound to the target it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    NoProgram,
    /// A macro target needs `target.macro` with a positive id.
    NoMacro,
    /// A local target needs `Rights::RUN`.
    Rights,
    ProgramNotInstalled(u64),
    /// The revision is installed at another version than the Trigger pins.
    ProgramVersion {
        program: u64,
        expected: u64,
        actual: u64,
    },
    ProgramDedicated(u64),
    /// The trigger asks for rights the program does not grant.
    ProgramRights,
    EntryNotFound {
        program: u64,
        function: String,
    },
    /// The trigger asks for rights the entry does not grant.
    EntryRights,
    /// The queue policy asks for concurrency the entry does not have.
    Policy {
        policy: Policy,
        access: Access,
    },
}
impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProgram => f.write_str("a program target needs target.program"),
            Self::NoMacro => f.write_str("a macro target needs target.macro"),
            Self::Rights => f.write_str("a program or macro target needs Rights::RUN"),
            Self::ProgramNotInstalled(id) => write!(f, "program {id} is not installed"),
            Self::ProgramVersion { program, expected, actual } => write!(
                f,
                "program {program} is version {actual}, the trigger pins version {expected}"
            ),
            Self::ProgramDedicated(id) => write!(f, "program {id} is bound to an exclusive instance"),
            Self::ProgramRights => f.write_str("the trigger asks for rights the program does not grant"),
            Self::EntryNotFound { program, function } => {
                write!(f, "program {program} exports no entry `{function}`")
            }
            Self::EntryRights => f.write_str("the trigger asks for rights the entry does not grant"),
            Self::Policy { policy, access } => {
                write!(f, "policy {policy} exceeds the entry ceiling {access:?}")
            }
        }
    }
}
impl std::error::Error for TargetError {}

/// Why `register_config` refused. No slot is taken when one of these is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    Invalid(Vec<Violation>),
    NoSuchSlot,
    Occupied,
    Rights,
    Target(TargetError),
    Admission,
    /// A budget field cannot take effect on this kernel (`rpm_class=voice`
    /// without voice slots or RPM, a raise above the hard ceiling).
    Budget(&'static str),
    /// The first timer slot is at or after `limits.expires_at_us`.
    NeverFires,
    /// A model instance that no prefix can carry: none was given, or the
    /// configuration does not fit it.
    Prompt,
    /// The configuration cannot be bound to a prefix.
    Binding(crate::prompt::BindError),
    /// The host's shared archive could not save the initial prefix or the
    /// host failed to register a SQL program.
    Archive(String),
}
impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(violations) => {
                f.write_str("invalid configuration:")?;
                for v in violations {
                    write!(f, " {} ({}): {}", v.path, v.rule, v.message)?;
                }
                Ok(())
            }
            Self::NoSuchSlot => f.write_str("no such slot"),
            Self::Occupied => f.write_str("the slot is not vacant"),
            Self::Rights => f.write_str("a trigger needs Rights::FIRE"),
            Self::Target(e) => write!(f, "{e}"),
            Self::Admission => f.write_str("the model quota does not fit"),
            Self::Budget(reason) => write!(f, "the budget cannot be bound: {reason}"),
            Self::NeverFires => f.write_str("the first timer slot is at or after expiry"),
            Self::Prompt => f.write_str("a model instance needs a prefix its configuration fits"),
            Self::Binding(e) => write!(f, "{e}"),
            Self::Archive(reason) => write!(f, "archive initialization failed: {reason}"),
        }
    }
}
impl std::error::Error for RegisterError {}

/// Why `replace_config` refused. The effective configuration is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceError {
    /// No live contract-configured instance has this handle.
    Unknown,
    Invalid(Vec<Violation>),
    Version {
        current: ConfigVersion,
        given: ConfigVersion,
    },
    /// A leaf that only creation, copy or an authorized reincarnate may give.
    NotEditable {
        path: String,
        class: ChangeClass,
    },
    Target(TargetError),
    Admission,
    /// A budget field of the replacement cannot take effect on this kernel.
    Budget(&'static str),
    /// The instance is already ending: it was taken out of service and is
    /// only waiting for its in-flight rounds to return.
    Ended,
    /// The new configuration equals the effective one: no leaf differs.
    NoChange,
    /// The first timer slot is at or after `limits.expires_at_us`.
    NeverFires,
    /// A capture feed id uses the bit that keeps capture feeds apart from
    /// the positions of input blocks.
    FeedId(u32),
}
impl fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => f.write_str("no such contract-configured instance"),
            Self::Invalid(violations) => {
                f.write_str("invalid configuration:")?;
                for v in violations {
                    write!(f, " {} ({}): {}", v.path, v.rule, v.message)?;
                }
                Ok(())
            }
            Self::Version { current, given } => {
                write!(f, "version {given} does not follow {current}")
            }
            Self::NotEditable { path, class } => {
                write!(f, "`{path}` is {class} and cannot be replaced")
            }
            Self::Target(e) => write!(f, "{e}"),
            Self::Admission => f.write_str("the model quota does not fit"),
            Self::Budget(reason) => write!(f, "the budget cannot be bound: {reason}"),
            Self::Ended => f.write_str("the instance is already ending"),
            Self::NoChange => f.write_str("the configuration is unchanged"),
            Self::NeverFires => f.write_str("the first timer slot is at or after expiry"),
            Self::FeedId(id) => write!(
                f,
                "capture feed id {id} uses the bit reserved for block positions"
            ),
        }
    }
}
impl std::error::Error for ReplaceError {}

fn ms(value: u64) -> u64 {
    value.saturating_mul(1000)
}

/// A subscriber matches an event name exactly; `*` on either side matches any.
fn matches_name(subscribed: &str, event: &str) -> bool {
    subscribed == event || subscribed == "*" || event == "*"
}

/// An unnamed legacy event reaches a subscriber that carries no name or `*`.
fn matches_unnamed(subscribed: &str) -> bool {
    subscribed.is_empty() || subscribed == "*"
}

fn subscription_name(config: &TriggerConfig) -> Option<&str> {
    let source = &config.source;
    match source.kind {
        SourceKind::Condition => Some(&source.condition.as_ref()?.r#ref),
        SourceKind::Signal => Some(&source.signal.as_ref()?.name),
        SourceKind::External => Some(&source.external.as_ref()?.channel),
        _ => None,
    }
}

pub(crate) fn named_subscription(config: &TriggerConfig) -> Option<(SourceKind, &str)> {
    if config.source.is_call_only() {
        return None;
    }
    Some((config.source.kind, subscription_name(config)?))
}

pub(crate) fn subscribes_to(config: &TriggerConfig, kind: SourceKind, name: &str) -> bool {
    named_subscription(config).is_some_and(|(k, sub)| k == kind && matches_name(sub, name))
}

impl Slot {
    /// A model changing to a program or macro gains RUN at installation,
    /// unless it has already been revoked for this generation. No other
    /// right is added. Cutover preflight and normal edits use the same rule.
    pub(crate) fn replacement_rights(&self, kind: TargetKind) -> Result<Rights, TargetError> {
        if kind == TargetKind::Llm {
            return Ok(self.rights);
        }
        if self.run_revoked && !self.rights.contains(Rights::RUN) {
            return Err(TargetError::Rights);
        }
        Ok(self.rights | Rights::RUN)
    }

    /// Source matching only. Program lookup and delivery must agree on
    /// which subscriptions can receive a handle-addressed call.
    pub(crate) fn accepts_signal(&self, named: Option<&str>) -> bool {
        if let Some(config) = &self.config {
            let source = &config.source;
            return source.kind == SourceKind::Signal
                && source.signal.as_ref().is_some_and(|spec| match named {
                    Some(name) => !source.is_call_only() && matches_name(&spec.name, name),
                    None => matches_unnamed(&spec.name),
                });
        }
        named.is_none() && self.schedule.is_some_and(|p| p.config.source == Source::Signal)
    }
}

/// Only a directed delivery whose host route has just been checked may
/// use a routed entry fence. No payload selects this authority.
#[derive(Clone, Copy)]
pub(crate) enum Delivery<'a> {
    Named(&'a str, Option<&'a Value>),
    Directed(Option<&'a Value>),
    HostRoute(Option<&'a Value>),
}

/// The payload a signal carries, checked against the contract's limits before
/// anything is delivered. `None` and `null` mean no payload.
fn checked_payload(
    payload: impl Into<Option<Value>>,
) -> Result<Option<Value>, crate::tools::Error> {
    let payload = payload.into().filter(|value| !value.is_null());
    match &payload {
        Some(value) if !crate::signals::payload_within_limits(value) => {
            Err(crate::tools::Error::Limit)
        }
        _ => Ok(payload),
    }
}

/// Deterministic offset in `[0, span)`. Slot, generation and tick are the only
/// inputs, so two kernels with the same registration history agree.
fn jitter_us(slot: usize, generation: u64, tick: u64, span: u64) -> u64 {
    if span == 0 {
        return 0;
    }
    let mut z = (slot as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ generation.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ tick.wrapping_mul(0x94D0_49BB_1331_11EB);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) % span
}

/// First timer slot of a configuration armed at `now`. A periodic source
/// without `first_ms` starts one period after creation.
pub(crate) fn first_slot(config: &TriggerConfig, now: u64) -> u64 {
    match config.source.kind {
        SourceKind::Once => config.source.at_ms.map_or(now, ms),
        SourceKind::Periodic => config
            .source
            .first_ms
            .map_or_else(|| now.saturating_add(ms(config.source.period_ms.unwrap_or(1))), ms),
        _ => 0,
    }
}

/// Start the scheduling state of a configuration. The monotonic guard survives.
/// Initial creation resets the cumulative ledgers (a fresh instance has no
/// history); a hot source replacement uses `rearm_source` so history survives.
fn arm(config: &TriggerConfig, now: u64, runtime: &mut ConfigRuntime) {
    let last = runtime.last;
    *runtime = ConfigRuntime {
        base: first_slot(config, now),
        last,
        ..Default::default()
    };
}

/// Cumulative ledger counters that outlive a source hot edit. The phase state
/// (base, tick, matched, cooldown, spent) belongs to the replaced source and is
/// reset by the new arm, while these counters and the monotonic `last` guard
/// keep their history.
#[derive(Clone, Copy, Default)]
struct ReArmHistory {
    opportunities: u64,
    ticks_skipped: u64,
    ticks_coalesced: u64,
    ticks_admission_refused: u64,
    event_offered: u64,
    event_admitted: u64,
    event_merged: u64,
    event_dropped: u64,
}

impl ReArmHistory {
    fn capture(runtime: &ConfigRuntime) -> Self {
        Self {
            opportunities: runtime.opportunities,
            ticks_skipped: runtime.ticks_skipped,
            ticks_coalesced: runtime.ticks_coalesced,
            ticks_admission_refused: runtime.ticks_admission_refused,
            event_offered: runtime.event_offered,
            event_admitted: runtime.event_admitted,
            event_merged: runtime.event_merged,
            event_dropped: runtime.event_dropped,
        }
    }

    /// Restore the cumulative counters after `arm` reset the runtime. The
    /// retired pending opportunities are already part of `opportunities`; the
    /// new terminal outcomes only add to skipped/coalesced.
    fn restore(self, runtime: &mut ConfigRuntime, skipped: u64, coalesced: u64) {
        runtime.opportunities = self.opportunities;
        runtime.ticks_skipped = self.ticks_skipped.saturating_add(skipped);
        runtime.ticks_coalesced = self.ticks_coalesced.saturating_add(coalesced);
        runtime.ticks_admission_refused = self.ticks_admission_refused;
        runtime.event_offered = self.event_offered;
        runtime.event_admitted = self.event_admitted;
        runtime.event_merged = self.event_merged;
        runtime.event_dropped = self.event_dropped;
    }
}

/// Next timer deadline including jitter.
pub(crate) fn due_of(index: usize, slot: &Slot, config: &TriggerConfig) -> u64 {
    tick_due(
        index,
        slot.generation,
        jitter_span(&config.source),
        slot.runtime.base,
        slot.runtime.tick,
    )
}

fn jitter_span(source: &crate::contract::config::SourceConfig) -> u64 {
    match source.kind {
        SourceKind::Periodic => ms(source.jitter_ms.unwrap_or(0)),
        _ => 0,
    }
}

/// Due instant of the timer tick numbered `tick` from `base`.
fn tick_due(index: usize, generation: u64, span: u64, base: u64, tick: u64) -> u64 {
    base.saturating_add(jitter_us(index, generation, tick, span))
}

/// Due instant of a later tick `offset` periods after `base`/`tick`.
fn due_after(index: usize, generation: u64, config: &TriggerConfig, base: u64, tick: u64, offset: u64) -> u64 {
    let period = ms(config.source.period_ms.unwrap_or(1));
    tick_due(
        index,
        generation,
        jitter_span(&config.source),
        base.saturating_add(period.saturating_mul(offset)),
        tick.saturating_add(offset),
    )
}

/// Number of periodic slots elapsed by `now`, including the slot that is
/// currently firing. A jittered next slot can fall after its nominal boundary,
/// so the nominal quotient alone would account a slot before its actual due.
fn elapsed_periodic_ticks(
    index: usize,
    generation: u64,
    config: &TriggerConfig,
    base: u64,
    tick: u64,
    now: u64,
) -> u64 {
    let period = ms(config.source.period_ms.unwrap_or(1));
    let mut missed = (now.saturating_sub(base)) / period + 1;
    while missed > 1 && due_after(index, generation, config, base, tick, missed - 1) > now {
        missed -= 1;
    }
    missed
}

/// Catch-up debt entries currently materialized across every slot. Restore
/// bounds the aggregate at the checkpoint format ceiling; scheduling budgets
/// new debt against the same number so a late tick cannot build a state that
/// durable recovery refuses, regardless of how many slots the kernel has.
fn outstanding_catch_up_debt(slots: &[Slot]) -> u64 {
    slots
        .iter()
        .filter(|slot| slot.config.is_some())
        .fold(0u64, |total, slot| {
            let debt = u64::from(slot.runtime.owed).max(slot.runtime.owed_due.len() as u64);
            total.saturating_add(debt)
        })
}

/// Clock, aggregate debt budget, remaining TickEvent budget and observation
/// sink of one missed-slot settlement. The caller starts the budget at the
/// 128-event settlement bound and deducts receipts it pushes before this
/// settlement, so the whole trigger pass stays within the bound.
struct TickSettlement<'a> {
    now: u64,
    outstanding_catch_up: u64,
    event_budget: usize,
    events: &'a mut VecDeque<TickEvent>,
}

/// Advance a Periodic schedule after its current tick was admitted and fired.
/// Extra ticks that elapsed while the host was late are settled according to
/// `schedule.missed`: skipped (visible), coalesced (dropped by the legacy
/// host-lag coalesce path), or queued as bounded catch-up debt with their
/// original opportunities. The fired tick itself is accounted by the caller.
fn advance_periodic_after_fire(
    index: usize,
    generation: u64,
    h: Handle,
    slot: &mut Slot,
    config: &TriggerConfig,
    settlement: TickSettlement<'_>,
) {
    let TickSettlement {
        now,
        outstanding_catch_up,
        event_budget,
        events,
    } = settlement;
    let event_limit = event_budget as u64;
    let period = ms(config.source.period_ms.unwrap_or(1));
    let base = slot.runtime.base;
    let tick = slot.runtime.tick;
    let missed = elapsed_periodic_ticks(index, generation, config, base, tick, now);
    let extra = missed.saturating_sub(1);
    let left = config
        .limits
        .max_fires
        .map_or(u64::from(u32::MAX), |n| u64::from(n).saturating_sub(slot.fires).saturating_sub(1));
    let rt = &mut slot.runtime;
    rt.opportunities = rt.opportunities.saturating_add(extra);
    match config.schedule.missed {
        Missed::Skip => {
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(extra);
            for k in 1..missed.min(event_limit + 1) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "skipped",
                    reason: Some("host_lag"),
                    merged_into: None,
                });
            }
        }
        Missed::Coalesce => {
            rt.ticks_coalesced = rt.ticks_coalesced.saturating_add(extra);
            let merged_into = now.saturating_add(period);
            for k in 1..missed.min(event_limit + 1) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "coalesced",
                    reason: Some("host_lag"),
                    merged_into: Some(merged_into),
                });
            }
        }
        Missed::CatchUp => {
            let room = u64::from(config.schedule.max_catch_up.unwrap_or(1))
                .min(left)
                .min(u64::from(MAX_CATCH_UP_DEBT))
                .saturating_sub(rt.owed_due.len() as u64)
                .min(
                    crate::checkpoint::MAX_RESTORED_OWED_DUE_TOTAL
                        .saturating_sub(outstanding_catch_up),
                );
            let cap = extra.min(room) as u32;
            for k in 1..=u64::from(cap) {
                let due = due_after(index, generation, config, base, tick, k);
                rt.owed_due.push_back(due);
                if k <= event_limit {
                    events.push_back(TickEvent {
                        trigger: h,
                        at_us: now,
                        opportunity_us: due,
                        outcome: "owed",
                        reason: None,
                        merged_into: None,
                    });
                }
            }
            rt.owed = rt.owed_due.len() as u32;
            let dropped = extra.saturating_sub(u64::from(cap));
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(dropped);
            for k in (1 + u64::from(cap))..missed.min(event_limit + 1) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "skipped",
                    reason: Some("catch_up_limit"),
                    merged_into: None,
                });
            }
        }
    }
    rt.base = base.saturating_add(missed.saturating_mul(period));
    rt.tick = tick.saturating_add(missed);
    if config.schedule.missed == Missed::Coalesce {
        rt.base = now.saturating_add(period);
    }
}

/// A due Periodic tick could not start because of this Trigger's own ceiling
/// or a follow leader. Apply `schedule.missed` to every tick elapsed up to
/// `now`, keeping the ledger exact and emitting one observable outcome per
/// tick (events may be bounded for an extreme stall; counters stay exact).
fn advance_periodic_blocked(
    index: usize,
    generation: u64,
    h: Handle,
    slot: &mut Slot,
    config: &TriggerConfig,
    reason: &'static str,
    settlement: TickSettlement<'_>,
) {
    let TickSettlement {
        now,
        outstanding_catch_up,
        event_budget,
        events,
    } = settlement;
    let event_limit = event_budget as u64;
    let period = ms(config.source.period_ms.unwrap_or(1));
    let base = slot.runtime.base;
    let tick = slot.runtime.tick;
    let missed = elapsed_periodic_ticks(index, generation, config, base, tick, now);
    let left = config
        .limits
        .max_fires
        .map_or(u64::from(u32::MAX), |n| u64::from(n).saturating_sub(slot.fires));
    slot.runtime.opportunities = slot
        .runtime
        .opportunities
        .saturating_add(missed.saturating_sub(1));
    match config.schedule.missed {
        Missed::Skip => {
            let rt = &mut slot.runtime;
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(missed);
            for k in 0..missed.min(event_limit) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "skipped",
                    reason: Some(reason),
                    merged_into: None,
                });
            }
            rt.pending_due = None;
            rt.trailing_due = None;
        }
        Missed::Coalesce => {
            let rt = &mut slot.runtime;
            let latest = due_after(index, generation, config, base, tick, missed - 1);
            let overwritten = missed.saturating_sub(1) + u64::from(rt.trailing_due.is_some());
            rt.ticks_coalesced = rt.ticks_coalesced.saturating_add(overwritten);
            let mut remaining = event_budget;
            if let Some(previous) = rt.trailing_due
                && remaining > 0
            {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: previous,
                    outcome: "coalesced",
                    reason: Some(reason),
                    merged_into: Some(latest),
                });
                remaining -= 1;
            }
            for k in 0..(missed - 1).min(remaining as u64) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "coalesced",
                    reason: Some(reason),
                    merged_into: Some(latest),
                });
            }
            rt.pending_due = None;
            rt.trailing_due = Some(latest);
        }
        Missed::CatchUp => {
            settle_periodic_blocked_catch_up(
                index,
                generation,
                h,
                slot,
                config,
                now,
                base,
                tick,
                missed,
                left,
                outstanding_catch_up,
                event_limit,
                events,
            );
        }
    }
    let rt = &mut slot.runtime;
    rt.base = base.saturating_add(missed.saturating_mul(period));
    rt.tick = tick.saturating_add(missed);
    if config.schedule.missed == Missed::Coalesce {
        rt.base = now.saturating_add(period);
    }
}

fn settle_periodic_blocked_catch_up(
    index: usize,
    generation: u64,
    h: Handle,
    slot: &mut Slot,
    config: &TriggerConfig,
    now: u64,
    base: u64,
    tick: u64,
    missed: u64,
    left: u64,
    outstanding_catch_up: u64,
    event_limit: u64,
    events: &mut VecDeque<TickEvent>,
) {
    let room = u64::from(config.schedule.max_catch_up.unwrap_or(1))
        .min(left)
        .min(u64::from(MAX_CATCH_UP_DEBT))
        .saturating_sub(slot.runtime.owed_due.len() as u64)
        .min(crate::checkpoint::MAX_RESTORED_OWED_DUE_TOTAL.saturating_sub(outstanding_catch_up));
    let cap = missed.min(room);
    let rt = &mut slot.runtime;
    for k in 0..cap {
        let due = due_after(index, generation, config, base, tick, k);
        rt.owed_due.push_back(due);
        if k < event_limit {
            events.push_back(TickEvent {
                trigger: h,
                at_us: now,
                opportunity_us: due,
                outcome: "owed",
                reason: None,
                merged_into: None,
            });
        }
    }
    rt.owed = rt.owed_due.len() as u32;
    let dropped = missed.saturating_sub(cap);
    rt.ticks_skipped = rt.ticks_skipped.saturating_add(dropped);
    for k in cap..missed.min(cap.saturating_add(event_limit)) {
        if k < event_limit {
            events.push_back(TickEvent {
                trigger: h,
                at_us: now,
                opportunity_us: due_after(index, generation, config, base, tick, k),
                outcome: "skipped",
                reason: Some("catch_up_limit"),
                merged_into: None,
            });
        }
    }
    rt.pending_due = None;
}

/// No new round starts while this holds: paused, staged, or draining towards a
/// replacement configuration.
pub(super) fn halted(slot: &Slot) -> bool {
    slot.paused
        || slot.awaiting.is_some()
        || slot.pending.is_some()
        || slot.dispatch.is_some_and(|p| !p.lifetime.enabled)
}

/// The instance has no round left to start.
pub(super) fn exhausted(slot: &Slot) -> bool {
    slot.runtime.spent
        || slot
            .dispatch
            .and_then(|p| p.lifetime.max_fires)
            .is_some_and(|n| slot.fires >= u64::from(n))
}

/// `lifecycle.renew_mode = once`: the instance ends after the round it started.
pub(super) fn single_round(slot: &Slot) -> bool {
    slot.fires >= 1 && slot.dispatch.is_some_and(|p| p.lifetime.once)
}

/// A pending confirmation is free, but it cannot outlive the right to
/// start a round. Admission and target availability are checked separately.
pub(super) fn grace_schedulable(slot: &Slot) -> bool {
    slot.state == State::PendingGrace
        && !slot.stopped
        && !halted(slot)
        && !exhausted(slot)
        && !single_round(slot)
        && slot.dispatch.is_some_and(|p| !p.capped(slot.active))
}

/// Whether a changed leaf belongs to the section that decides when rounds start.
///
/// `source` and `schedule` decide the timer's first/next slot. `limits`
/// bounds how many rounds may run and when the instance expires; it does not
/// decide when a round starts. In particular, shortening
/// `limits.expires_at_us` below the next due is a valid hot edit that makes
/// the instance expire before that due; it must not be refused as `NeverFires`
/// (which is about a first timer slot that can never fire at all). Changes to
/// source/schedule still take the `NeverFires` check below, using the new
/// expiry, so an edit that moves the slot to/after expiry stays refused.
fn scheduling_leaf(path: &FieldPath) -> bool {
    matches!(
        path.segments().first(),
        Some(field::Segment::Name(name)) if name == "source" || name == "schedule"
    )
}

/// Every leaf whose value differs, in document order of the new tree.
pub(crate) fn diff(before: &TriggerConfig, after: &TriggerConfig) -> Vec<FieldChange> {
    let (previous, current) = before.changed_components(after);
    let old: BTreeMap<String, (FieldPath, Value)> = leaves_of(&previous)
        .into_iter()
        .map(|(path, value)| (path.to_string(), (path, value)))
        .collect();
    let mut changes = Vec::new();
    let mut kept = Vec::new();
    for (path, value) in leaves_of(&current) {
        let previous = old.get(&path.to_string()).map(|(_, v)| v);
        if previous != Some(&value) {
            changes.push(FieldChange {
                path: path.clone(),
                before: previous.cloned(),
                after: value,
            });
        }
        kept.push(path.to_string());
    }
    for (text, (path, value)) in old {
        if !kept.contains(&text) {
            changes.push(FieldChange {
                path,
                before: Some(value),
                after: Value::Null,
            });
        }
    }
    changes
}

/// The runtime assigns the instance id and the management ceiling.
fn normalized(config: &TriggerConfig, id: String, ring: crate::Ring) -> Arc<TriggerConfig> {
    let ring = match ring {
        crate::Ring::System => crate::contract::config::Ring::System,
        crate::Ring::Supervisor => crate::contract::config::Ring::Supervisor,
        crate::Ring::Reactor => crate::contract::config::Ring::Reactor,
    };
    let mut config = config.clone();
    config.identity.id = id;
    config.identity.ring = ring;
    Arc::new(config)
}

impl Kernel {
    /// A signal endpoint accepting only this physical rectangle. It cannot
    /// independently read the desktop. The caller still supplies a frame grant.
    pub fn register_roi_trigger(
        &mut self,
        index: usize,
        rights: Rights,
        config: Trigger,
        region: crate::roi::Roi,
    ) -> Option<Handle> {
        self.register_roi_in_ring(crate::Ring::Reactor, index, rights, config, region)
    }
    pub fn register_roi_in_ring(
        &mut self,
        ring: crate::Ring,
        index: usize,
        rights: Rights,
        config: Trigger,
        region: crate::roi::Roi,
    ) -> Option<Handle> {
        if config.source != Source::Signal
            || rights.contains(Rights::VIEW)
            || !matches!(config.target, Target::Program(_) | Target::Function(_))
            || !self.programs.contains_key(&config.target.program_id()?)
        {
            return None;
        }
        let h = self.register_in_ring(ring, index, rights, config)?;
        self.slots[index].schedule.as_mut()?.region = Some(region);
        Some(h)
    }
    pub fn roi_plan(&self, handles: &[Handle]) -> Option<crate::roi::RoiPlan> {
        let mut regions = Vec::new();
        for &h in handles {
            if !self.permits(h, Rights::FIRE | Rights::RUN) {
                return None;
            }
            let r = self.lookup(h)?.schedule?.region?;
            if !regions.contains(&r) {
                regions.push(r);
            }
            if regions.len() > 16 {
                return None;
            }
        }
        crate::roi::RoiPlan::new(&regions)
    }
    /// What a round of this instance executes. A macro round borrows the legacy
    /// program lane of its macro id; the configuration snapshot is the authority.
    pub fn target(&self, h: Handle) -> Option<Target> {
        let s = self.lookup(h)?;
        match &s.config {
            Some(config) => self.target_of(config),
            None => Some(s.schedule.map_or(Target::Llm, |p| p.config.target)),
        }
    }

    pub fn register_trigger(
        &mut self,
        index: usize,
        rights: Rights,
        config: Trigger,
    ) -> Option<Handle> {
        self.register_in_ring(crate::Ring::Reactor, index, rights, config)
    }

    /// Privileged host registration. Never accept ring identity from event data.
    pub fn register_in_ring(
        &mut self,
        ring: crate::Ring,
        index: usize,
        rights: Rights,
        config: Trigger,
    ) -> Option<Handle> {
        if !self.accepts(&config, rights)
            || self
                .admission
                .as_ref()
                .is_some_and(|a| !a.fits(&self.slots, config))
        {
            return None;
        }
        let due = match config.source {
            Source::Once { at_us } => at_us,
            Source::Periodic { first_us, .. } => first_us,
            _ => 0,
        };
        if due >= config.expires_us {
            return None;
        }
        let program = config.target.program_id().is_some();
        if program && !rights.contains(Rights::RUN) {
            return None;
        }
        let h = self.register(index, rights)?;
        self.slots[index].ring = ring;
        if program {
            self.slots[index].cancellation = Some(Default::default());
        }
        self.slots[index].schedule = Some(ScheduleState {
            config,
            region: None,
            matched: false,
            due,
            remaining: config.max_fires.get(),
            last: 0,
        });
        self.index_scheduler_slot(index);
        Some(h)
    }

    /// A legacy trigger as a contract configuration, through `contract::compat`.
    /// The kernel fills what a legacy trigger does not carry: a condition ref, a
    /// signal name and an external channel become `*`, a named entry keeps its
    /// exported name. A `Target::Program` without entries stays invalid until
    /// the caller names a function.
    pub fn config_of(&self, trigger: &Trigger) -> (TriggerConfig, Vec<Unmapped>) {
        let (mut config, lost) = compat::from_legacy_trigger(trigger);
        match trigger.source {
            Source::Condition { .. } => {
                if let Some(c) = config.source.condition.as_mut() {
                    c.r#ref = "*".to_string();
                }
            }
            Source::Signal => {
                if let Some(s) = config.source.signal.as_mut() {
                    s.name = "*".to_string();
                }
            }
            Source::External => {
                if let Some(e) = config.source.external.as_mut() {
                    e.channel = "*".to_string();
                }
            }
            _ => {}
        }
        if let (Some(name), Some(p)) = (self.entry_name(trigger.target), config.target.program.as_mut()) {
            p.function = name.to_string();
        }
        (config, lost)
    }

    /// Bind a validated configuration to a vacant slot. The kernel stores a
    /// normalized copy: `identity.id` and `identity.ring` are runtime assigned.
    /// A refused registration takes no slot.
    pub fn register_config(
        &mut self,
        index: usize,
        ring: crate::Ring,
        rights: Rights,
        config: Arc<TriggerConfig>,
        now: u64,
    ) -> Result<Handle, RegisterError> {
        self.register_config_with(index, ring, rights, config, now, |_| Ok(()))
    }

    /// Run the host's final fallible preparation after admission checks, while
    /// the slot is still vacant. The exclusive borrow keeps this generation
    /// reserved until installation. Never publish the handle on failure.
    pub(crate) fn register_config_with(
        &mut self,
        index: usize,
        ring: crate::Ring,
        rights: Rights,
        config: Arc<TriggerConfig>,
        now: u64,
        prepare: impl FnOnce(Handle) -> Result<(), RegisterError>,
    ) -> Result<Handle, RegisterError> {
        self.can_adopt(index, rights, &config, now, None)?;
        let generation = self.slots[index]
            .generation
            .checked_add(1)
            .ok_or(RegisterError::Occupied)?;
        let next = Handle {
            kernel: self.id,
            slot: index,
            generation,
        };
        prepare(next)?;
        let h = self.install_instance(index, ring, rights, config, now);
        debug_assert_eq!(h, next);
        let config = self.slots[index]
            .config
            .clone()
            .expect("the instance was just bound");
        self.record_config_event(ConfigEvent::created(&Snapshot {
            version: ConfigVersion::FIRST,
            at_us: now,
            by: Actor::Host,
            config,
        }));
        Ok(h)
    }

    /// Everything that could refuse an instance, judged on the world as it is:
    /// the configuration at `now`, the target, the model quota and the first
    /// timer slot. `replacing` is the slot whose load a new generation takes
    /// over. Nothing is changed.
    pub(crate) fn can_adopt(
        &mut self,
        index: usize,
        rights: Rights,
        config: &TriggerConfig,
        now: u64,
        replacing: Option<usize>,
    ) -> Result<(), RegisterError> {
        // A capture feed id whose CAPTURE_FEED_ID_OFFSET bit is set can never
        // bind to the reserved internal feed id space; report that binding
        // mismatch before structural validation, so the alias and high-bit
        // cases keep the same FeedId diagnostic in every view configuration.
        if let Some(feed) = config
            .capture
            .feeds
            .iter()
            .find(|feed| feed.id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0)
        {
            return Err(RegisterError::Binding(crate::prompt::BindError::FeedId(
                feed.id,
            )));
        }
        // Structural rules plus the one that needs the clock: the instance must
        // not be expired at `now`.
        crate::contract::validate_at(config, now).map_err(RegisterError::Invalid)?;
        let s = self.slots.get(index).ok_or(RegisterError::NoSuchSlot)?;
        if replacing.is_none() && s.state != State::Vacant {
            return Err(RegisterError::Occupied);
        }
        if !rights.contains(Rights::FIRE) {
            return Err(RegisterError::Rights);
        }
        self.check_target(config, rights)
            .map_err(RegisterError::Target)?;
        // A reincarnation replaces the same slot's current generation: the
        // old live Handle is the instance being replaced, so its own voice or
        // burst binding moves to the new generation instead of looking like a
        // second owner. A fresh register/new/copy has `replacing=None` and
        // therefore cannot take another live owner's lane.
        let replacing_handle = replacing.map(|slot| Handle {
            kernel: self.id,
            slot,
            generation: self.slots[slot].generation,
        });
        if let Some(reason) = self.budget_refusal(config.budget_request(), replacing_handle, now) {
            return Err(RegisterError::Budget(reason));
        }
        if let Some(a) = &mut self.admission {
            let _ = a.advance(now);
            if !a.fits_config(&self.slots, config, replacing, now) {
                return Err(RegisterError::Admission);
            }
        }
        if matches!(config.source.kind, SourceKind::Once | SourceKind::Periodic)
            && first_slot(config, now) >= config.limits.expires_at_us.unwrap_or(u64::MAX)
        {
            return Err(RegisterError::NeverFires);
        }
        Ok(())
    }

    /// Bind a checked instance to its slot. Nothing here can fail.
    pub(crate) fn install_instance(
        &mut self,
        index: usize,
        ring: crate::Ring,
        rights: Rights,
        config: Arc<TriggerConfig>,
        now: u64,
    ) -> Handle {
        self.clock = self.clock.max(now);
        self.discard_pending_offer(index, now, "config_changed");
        let h = self.register(index, rights).expect("the slot was checked");
        let config = normalized(&config, crate::harness::id(h), ring);
        let s = &mut self.slots[index];
        s.ring = ring;
        if config.target.kind != TargetKind::Llm {
            s.cancellation = Some(Default::default());
        }
        s.created_at_us = now;
        s.updated_at_us = now;
        arm(&config, now, &mut s.runtime);
        self.publish_config(index, config, ConfigVersion::FIRST);
        self.rebind(index);
        h
    }

    /// Everything that could refuse the next generation of a contract instance
    /// in the slot of the old one, judged on the world as it is. Nothing is
    /// changed. `point` is the prefix a model instance inherits: it needs one
    /// that fits.
    pub(crate) fn can_reincarnate(
        &mut self,
        old: Handle,
        rights: Rights,
        config: &TriggerConfig,
        point: Option<&Arc<crate::prompt::CachePoint>>,
        now: u64,
    ) -> Result<(), RegisterError> {
        let s = self.lookup(old).ok_or(RegisterError::NoSuchSlot)?;
        // A pending child belongs to the creating turn. Retiring it now
        // would lose that dependency, and transferring it could give a
        // different owner the parent's future commit.
        if s.config.is_none() || s.terminal.is_some() || s.state == State::Draining || s.awaiting.is_some() {
            return Err(RegisterError::Occupied);
        }
        self.can_adopt(old.slot, rights, config, now, Some(old.slot))?;
        if config.target.kind == TargetKind::Llm {
            let point = point.ok_or(RegisterError::Prompt)?;
            if !self.can_bind_config_prompt(config, point) {
                return Err(RegisterError::Prompt);
            }
        }
        Ok(())
    }

    /// Retire the old generation and bind the next one in its slot. Call it
    /// only after `can_reincarnate` said yes on the same world: nothing here
    /// can fail.
    pub(crate) fn commit_reincarnate(
        &mut self,
        old: Handle,
        ring: crate::Ring,
        rights: Rights,
        config: Arc<TriggerConfig>,
        point: Option<Arc<crate::prompt::CachePoint>>,
        now: u64,
    ) -> Handle {
        // The old generation is being replaced. Settle its CatchUp debt at
        // this explicit terminal transition with the caller's `now`; the
        // `revoke` below calls the same entry again for its own terminal
        // branch, where the debt is already zero, so nothing double-counts
        // and the receipt time is not pulled back to a stale `self.clock`.
        self.settle_catch_up_debt_at_terminal(old.slot, now, "revoked");
        self.revoke(None, old, Rights::ALL, |_, _, _| true);
        self.slots[old.slot].terminal_reported = true;
        self.slots[old.slot].retire_now();
        let h = self.install_instance(old.slot, ring, rights, config.clone(), now);
        if config.target.kind == TargetKind::Llm
            && let Some(point) = point
        {
            self.install_config_prompt(h, point);
        }
        h
    }

    /// The effective configuration of a contract-configured instance.
    pub fn config(&self, h: Handle) -> Option<&Arc<TriggerConfig>> {
        self.lookup(h)?.config.as_ref()
    }

    /// Check both effective and parked subscriptions to a named external
    /// channel, signal or condition. Includes paused instances and excludes
    /// call-only signals. This neither admits work nor reserves the name.
    pub fn has_named_subscription(&self, h: Handle, kind: SourceKind, name: &str) -> bool {
        let Some(slot) = self.lookup(h) else { return false };
        let matches = |config: &TriggerConfig| subscribes_to(config, kind, name);
        slot.config.as_deref().is_some_and(matches)
            || slot.pending.as_ref().is_some_and(|(next, _)| matches(next))
    }

    /// The observable state of an instance. A legacy slot is derived from its
    /// `ScheduleState`; a contract instance that ended naturally has no state.
    pub fn state(&self, h: Handle) -> Option<TriggerState> {
        if h.kernel != self.id {
            return None;
        }
        let s = self.slots.get(h.slot).filter(|s| s.generation == h.generation)?;
        let mut parts = match &s.config {
            Some(config) => {
                if s.state == State::Vacant && s.terminal.is_none() {
                    return None;
                }
                StateParts {
                    status: match s.state {
                        State::Vacant => s.terminal?,
                        State::Running if s.pending.is_some() => Status::Draining,
                        // The contract has no `stopped` status: an instance
                        // that starts no further round reads as revoked. The
                        // harness reports it as `stopped`.
                        State::Running if s.stopped => Status::Revoked,
                        State::Running if s.paused || !config.lifecycle.enabled => Status::Paused,
                        State::Running => Status::Running,
                        State::PendingGrace if s.pending.is_some() => Status::Draining,
                        State::PendingGrace if s.paused || !config.lifecycle.enabled => Status::Paused,
                        State::PendingGrace => Status::PendingGrace,
                        State::InGrace => Status::InGrace,
                        State::Draining => Status::Draining,
                    },
                    fires: s.fires,
                    remaining_fires: config
                        .limits
                        .max_fires
                        .map(|n| u64::from(n).saturating_sub(s.fires)),
                    last_fire_us: s.last_fire_us,
                    next_due_us: None,
                    inflight: 0,
                    created_at_us: s.created_at_us,
                    updated_at_us: s.updated_at_us,
                    version: s.version,
                    generation: s.generation,
                    last_error: s.last_error.clone(),
                }
            }
            None => {
                let p = s.schedule?;
                if s.state == State::Vacant {
                    return None;
                }
                StateParts {
                    status: match s.state {
                        State::Running if s.paused => Status::Paused,
                        State::Running => Status::Running,
                        State::PendingGrace => Status::PendingGrace,
                        State::InGrace => Status::InGrace,
                        State::Draining => Status::Draining,
                        State::Vacant => return None,
                    },
                    fires: u64::from(p.config.max_fires.get() - p.remaining),
                    remaining_fires: Some(p.remaining.into()),
                    last_fire_us: (p.last > 0).then_some(p.last),
                    next_due_us: None,
                    inflight: 0,
                    created_at_us: 0,
                    updated_at_us: self.clock,
                    version: ConfigVersion::FIRST,
                    generation: s.generation,
                    last_error: None,
                }
            }
        };
        parts.next_due_us = self.next_due_us(h);
        parts.inflight = s.active as u32;
        parts.generation = s.generation;
        Some(TriggerState::new(parts))
    }

    /// Stop the emission of a contract-configured instance without retiring
    /// it: the fire bit goes, no timer and no Grace round starts any more, the
    /// rounds in flight finish with the permissions they have, and the slot
    /// stays taken until the instance is deleted, expires or is stopped for
    /// good. A later `resume`, `set` or host replacement does not undo it;
    /// only a new generation emits again.
    ///
    /// `revoke` with `Rights::FIRE` keeps its own meaning: it retires the
    /// generation.
    pub fn stop_firing(&mut self, h: Handle) -> bool {
        if !self.can_stop_firing(h) {
            return false;
        }
        self.discard_pending_offer(h.slot, self.clock, "stopped");
        // A fire-only stop keeps the record but this generation never emits
        // again: its CatchUp debt is dead and settles as skipped.
        self.settle_catch_up_debt_at_terminal(h.slot, self.clock, "stopped");
        let s = &mut self.slots[h.slot];
        s.stopped = true;
        s.rights.0 &= !Rights::FIRE.0;
        // A Grace round that was pending is cancelled. A replacement the host
        // parked still takes effect once the rounds in flight have drained.
        if matches!(s.state, State::PendingGrace | State::InGrace) {
            s.state = State::Running;
        }
        s.updated_at_us = self.clock;
        true
    }
    /// The gates of `stop_firing`, without the change: whether it would stop
    /// this instance right now.
    pub(crate) fn can_stop_firing(&self, h: Handle) -> bool {
        self.slots.get(h.slot).is_some_and(|s| {
            h.kernel == self.id
                && s.generation == h.generation
                && s.state != State::Vacant
                && s.config.is_some()
                && s.terminal.is_none()
        })
    }
    /// Whether the emission of this instance was stopped without retiring it.
    pub fn is_stopped(&self, h: Handle) -> bool {
        self.lookup(h).is_some_and(|s| s.stopped)
    }
    /// Number of slots that are not vacant.
    pub fn live_instances(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.state != State::Vacant)
            .count()
    }
    /// The latest version the slot has seen, a parked replacement included.
    pub(crate) fn latest_version(&self, h: Handle) -> Option<ConfigVersion> {
        let s = self.lookup(h)?;
        Some(s.pending.as_ref().map_or(s.version, |(_, v)| *v))
    }

    /// Replace the configuration of an instance. The version must follow the
    /// latest version the slot has seen, a parked one included.
    ///
    /// Every decision is taken against the configuration that is in effect
    /// now, never against a parked one: as long as a leaf whose change class is
    /// `drain` differs from the effective configuration, the whole new
    /// configuration stays parked until the in-flight rounds of the slot have
    /// drained, and the instance starts no new round meanwhile. Sending the
    /// effective configuration back with a higher version cancels a parked
    /// replacement and advances the version without rearming the instance.
    /// A change with `re_admit` budget impact is admitted again,
    /// with the slot's own current load excluded. The event is emitted when the
    /// new configuration takes effect.
    /// A replacement retaining a parked archive prefix must keep its rewind
    /// budget. Use the Harness to resolve the prefix under a different gate.
    pub fn replace_config(
        &mut self,
        h: Handle,
        next: Arc<TriggerConfig>,
        version: ConfigVersion,
        now: u64,
    ) -> Result<(), ReplaceError> {
        let (next, plan) = self.check_replacement(h, &next, version, now)?;
        let slot = &self.slots[h.slot];
        if plan != Plan::Cancel
            && let Some((parked, _)) = &slot.pending
            && carries_parked_prefix(slot, &next)
            && parked.context.rewind_gate != next.context.rewind_gate
        {
            return Err(ReplaceError::Budget(
                "changing a parked node prefix budget requires an archive rebind",
            ));
        }
        self.commit_replacement(h, next, plan, version, now, true);
        Ok(())
    }

    /// Decide a replacement without changing anything.
    pub(crate) fn check_replacement(
        &mut self,
        h: Handle,
        next: &Arc<TriggerConfig>,
        version: ConfigVersion,
        now: u64,
    ) -> Result<(Arc<TriggerConfig>, Plan), ReplaceError> {
        self.clock = self.clock.max(now);
        let s = self.lookup(h).ok_or(ReplaceError::Unknown)?;
        let current = s.config.as_ref().ok_or(ReplaceError::Unknown)?;
        if s.terminal.is_some() || s.state == State::Draining {
            return Err(ReplaceError::Ended);
        }
        let latest = s.pending.as_ref().map_or(s.version, |(_, v)| *v);
        if version <= latest {
            return Err(ReplaceError::Version {
                current: latest,
                given: version,
            });
        }
        if let Some(feed) = next
            .capture
            .feeds
            .iter()
            .find(|feed| feed.id & crate::prompt::CAPTURE_FEED_ID_OFFSET != 0)
        {
            return Err(ReplaceError::FeedId(feed.id));
        }
        crate::contract::validate_at(next, now).map_err(ReplaceError::Invalid)?;
        let next: Arc<TriggerConfig> = if next.identity.id == current.identity.id {
            next.clone()
        } else {
            let mut fixed = (**next).clone();
            fixed.identity.id = current.identity.id.clone();
            Arc::new(fixed)
        };
        let changes = diff(current, &next);
        let active = s.active;
        let parked = s.pending.is_some();
        let armed = due_of(h.slot, s, &next);
        if changes.is_empty() {
            // A parked replacement is cancelled by sending the effective
            // configuration back under a higher version.
            return if parked {
                Ok((next, Plan::Cancel))
            } else {
                Err(ReplaceError::NoChange)
            };
        }
        // The anchor text alone is hot. Once a history prefix is waiting
        // for active rounds, a subsequent hot edit cannot install it early.
        let mut drain = carries_parked_prefix(s, &next);
        let mut re_admit = false;
        for change in &changes {
            let Some(spec) = field::lookup(&change.path) else {
                return Err(ReplaceError::NotEditable {
                    path: change.path.to_string(),
                    class: ChangeClass::Runtime,
                });
            };
            match spec.change {
                ChangeClass::Hot => {}
                ChangeClass::Drain => drain = true,
                class => {
                    return Err(ReplaceError::NotEditable {
                        path: change.path.to_string(),
                        class,
                    });
                }
            }
            re_admit |= spec.budget == BudgetImpact::ReAdmit;
        }
        let target_rights = s.replacement_rights(next.target.kind).map_err(ReplaceError::Target)?;
        self.check_target(&next, target_rights).map_err(ReplaceError::Target)?;
        // Voice binding and the temporary raise are host-side effects of these
        // budget fields. A replacement that asks for something the configured
        // admission cannot grant is refused before it is parked or committed.
        if let Some(reason) = self.budget_refusal(next.budget_request(), Some(h), now) {
            return Err(ReplaceError::Budget(reason));
        }
        if re_admit
            && let Some(a) = &mut self.admission
        {
            let _ = a.advance(now);
            if !a.fits_config(&self.slots, &next, Some(h.slot), now) {
                return Err(ReplaceError::Admission);
            }
        }
        // Only a change to what decides the schedule recomputes the first slot.
        // A pure hot edit neither re-arms the instance nor is refused because
        // the instance is about to expire.
        if changes.iter().any(|change| scheduling_leaf(&change.path))
            && matches!(next.source.kind, SourceKind::Once | SourceKind::Periodic)
        {
            let due = if changes.iter().any(|change| {
                matches!(change.path.segments().first(), Some(field::Segment::Name(name)) if name == "source")
            }) {
                first_slot(&next, now)
            } else {
                armed
            };
            if due >= next.limits.expires_at_us.unwrap_or(u64::MAX) {
                return Err(ReplaceError::NeverFires);
            }
        }
        Ok((next, if drain && active > 0 { Plan::Park } else { Plan::Install }))
    }

    pub(crate) fn commit_replacement(
        &mut self,
        h: Handle,
        next: Arc<TriggerConfig>,
        plan: Plan,
        version: ConfigVersion,
        now: u64,
        emit: bool,
    ) {
        self.discard_pending_offer(h.slot, now, "config_changed");
        let s = &mut self.slots[h.slot];
        s.updated_at_us = now;
        // Drop a superseded binding at acceptance, including when another
        // parked revision replaces it and rebind() is not called yet.
        if (plan == Plan::Cancel || !carries_parked_prefix(s, &next))
            && let Some(recipe) = &mut s.recipe
            && recipe.pending_anchor.is_some()
        {
            Arc::make_mut(recipe).pending_anchor = None;
        }
        match plan {
            Plan::Cancel => {
                // The effective contents are unchanged, but the rollback is
                // itself an accepted revision. Forgetting it would let a stale
                // writer reuse the old version and undo the cancellation.
                s.pending = None;
                s.version = version;
            }
            Plan::Park => s.pending = Some((next, version)),
            Plan::Install => {
                s.pending = None;
                self.install_config(h.slot, next, version, now, emit);
                // With no outstanding turn there is no later completion
                // to retire a generation whose new limit is already spent.
                self.settle_fire_limit(h.slot, now);
            }
        }
    }

    /// Report the end of an instance through the kernel's own event only when
    /// the caller has not reported it already.
    pub(crate) fn suppress_terminal(&mut self, h: Handle) {
        if let Some(s) = self.slots.get_mut(h.slot) {
            s.terminal_reported = true;
        }
    }

    fn record_config_event(&mut self, event: ConfigEvent) {
        self.events.push_back(crate::QueuedConfigEvent { event, parked: false });
    }

    /// Take every event that is due, in order. Terminal events are produced
    /// here, so a caller sees them after any call that ended an instance.
    pub fn drain_events(&mut self) -> Vec<ConfigEvent> {
        self.drain_config_queue().map(|queued| queued.event).collect()
    }

    pub(super) fn drain_config_queue(&mut self) -> impl Iterator<Item = crate::QueuedConfigEvent> {
        self.settle();
        self.events.drain(..)
    }

    /// Turn every terminal status that has not been reported yet into an event.
    /// A slot that is reused before the queue is drained still reports the end
    /// of its previous generation.
    pub(crate) fn settle(&mut self) {
        for slot in 0..self.slots.len() {
            let s = &self.slots[slot];
            if s.config.is_none() || s.terminal.is_none() || s.terminal_reported {
                continue;
            }
            let at = if s.terminal_at > 0 {
                s.terminal_at
            } else {
                self.clock
            };
            let Some(config) = s.config.clone() else {
                continue;
            };
            let snapshot = Snapshot {
                version: s.version,
                at_us: at,
                by: s.terminal_by.clone().unwrap_or(Actor::Host),
                config,
            };
            let Some(status) = s.terminal else {
                continue;
            };
            let event = match status {
                Status::Expired => ConfigEvent::expired(&snapshot, at),
                Status::Exhausted => ConfigEvent::exhausted(&snapshot, at),
                _ => ConfigEvent::revoked(&snapshot, at, snapshot.by.clone(), None),
            };
            self.record_config_event(event);
            self.slots[slot].terminal_reported = true;
        }
    }

    /// One scheduler pass over the contract-configured instances. Due timers
    /// and pending Grace rounds start in `schedule.priority` order, highest
    /// first, then by due time. Legacy slots are left to `Harness::ready`.
    pub fn ready(&mut self, now: u64, admit: impl FnMut(Handle) -> bool) -> Vec<Turn> {
        self.ready_skipping(now, |_| false, admit)
    }

    /// `ready` without the instances `skip` names: they are not offered at
    /// all, so nothing is spent and no admission decision is made for them,
    /// until `skip` stops naming them.
    pub fn ready_skipping(
        &mut self,
        now: u64,
        mut skip: impl FnMut(Handle) -> bool,
        mut admit: impl FnMut(Handle) -> bool,
    ) -> Vec<Turn> {
        self.settle_pending_events(now);
        self.expire(now);
        let mut due: Vec<(u8, u64, usize)> = Vec::new();
        // Contract candidates are partitioned by provider/model route. Walk
        // each bucket directly so a pass never flattens the whole index into a
        // fresh Vec. Legacy schedule-only slots are handled by Harness::ready.
        let routes: Vec<SchedulerModelKey> = self.scheduler_model_slots.keys().cloned().collect();
        for route in routes {
            let slots = self.scheduler_model_slots(
                route.provider.as_deref(),
                route.model.as_deref(),
            );
            for &slot in slots {
                let s = &self.slots[slot];
                let Some(plan) = s.dispatch else { continue };
                if s.state == State::Vacant {
                    continue;
                }
                let h = Handle {
                    kernel: self.id,
                    slot,
                    generation: s.generation,
                };
                if skip(h) {
                    continue;
                }
                let priority = plan.priority;
                if s.stopped {
                    continue;
                }
                if s.runtime.pending_offer.is_some() {
                    // A pending broadcast offer waits for its own in-flight ceiling
                    // to clear; do not spin on it every pass while capped.
                    if !plan.capped(s.active)
                        && let Some(at) = s.runtime.pending_offer.as_ref().map(|p| p.opportunity_us)
                    {
                        due.push((priority, at, slot));
                    }
                } else if s.state == State::PendingGrace || s.runtime.owed > 0 {
                    due.push((priority, now, slot));
                } else if let Some(at) = s.scheduled_us(slot)
                    && at <= now
                {
                    due.push((priority, at, slot));
                }
            }
        }
        due.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut out = Vec::new();
        for (_, _, slot) in due {
            let s = &self.slots[slot];
            let h = Handle {
                kernel: self.id,
                slot,
                generation: s.generation,
            };
            let pending = s.runtime.pending_offer.is_some();
            let event = if s.state == State::PendingGrace {
                Event::Grace
            } else {
                Event::Timer
            };
            // One attempt per slot per pass: a catch-up debt, coalesced trailing
            // tick or latest-wins pending event never drains a backlog at once.
            let turn = if pending {
                self.retry_pending_event(h, now, || admit(h))
            } else {
                self.trigger(h, event.clone(), now, || admit(h))
            };
            if let Some(t) = turn {
                out.push(t);
            }
        }
        out
    }

    /// Deliver one named event to every contract instance that subscribes to
    /// it, in priority order. Unnamed legacy events reach subscribers without a
    /// name. Timers and Grace are not broadcast.
    pub fn deliver(
        &mut self,
        event: impl Into<Event>,
        now: u64,
        admit: impl FnMut(Handle) -> bool,
    ) -> Vec<Turn> {
        self.deliver_with(event, None, now, admit)
            .unwrap_or_default()
    }

    /// `deliver` with a payload. Every round it starts reads the payload with
    /// `Turn::signal_payload`; the host is the sender, so there is none to
    /// read. A payload over the contract's limits is refused with
    /// `Error::Limit` and no round starts.
    pub fn deliver_with(
        &mut self,
        event: impl Into<Event>,
        payload: impl Into<Option<Value>>,
        now: u64,
        mut admit: impl FnMut(Handle) -> bool,
    ) -> Result<Vec<Turn>, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        let event = event.into();
        self.clock = self.clock.max(now);
        // Settle pending lifetimes, but do not retire expired subscribers before
        // target selection: a fresh broadcast hitting one still gets its one
        // visible dropped/expired receipt before `end` retires the instance.
        self.settle_pending_events(now);
        let targets = match &event {
            Event::ConditionNamed { name, .. } => {
                self.subscribers(SourceKind::Condition, Some(name))
            }
            Event::Condition(_) => self.subscribers(SourceKind::Condition, None),
            Event::Signal { name } => self.signal_subscribers(name),
            Event::ExternalChannel { channel } => {
                self.subscribers(SourceKind::External, Some(channel))
            }
            Event::External => self.subscribers(SourceKind::External, None),
            // FrameChange is a local watcher decision, not a broadcast address:
            // numeric feed ids live in each Trigger's own capture.feeds namespace.
            // Only the Host's directed deliver_frame_change_to(target, ...) may
            // start the actual emitter's round.
            Event::FrameChange { .. } => Vec::new(),
            Event::Timer | Event::Grace => Vec::new(),
        };
        let turns = targets
            .into_iter()
            .filter_map(|h| self.trigger_retaining(h, event.clone(), payload.as_ref(), now, || admit(h)))
            .collect();
        Ok(turns)
    }

    /// Deliver one named external channel event to exactly one contract
    /// instance, with a bounded host-supplied data payload. Used by the trusted
    /// local voice gate: other subscribers on the same channel are neither
    /// started nor charged an admission refusal, and the payload cannot become
    /// a signal/tool call (no reply channel, sender None).
    pub fn deliver_external_to(
        &mut self,
        target: Handle,
        channel: &str,
        payload: impl Into<Option<Value>>,
        now: u64,
        mut admit: impl FnMut(Handle) -> bool,
    ) -> Result<Vec<Turn>, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        self.clock = self.clock.max(now);
        let subscribes = self.lookup(target).and_then(|s| s.config.as_ref()).is_some_and(|c| {
            c.source.kind == crate::contract::config::SourceKind::External
                && c.source.external.as_ref().is_some_and(|e| matches_name(&e.channel, channel))
        });
        if !subscribes {
            return Ok(Vec::new());
        }
        let Some(mut turn) = self.trigger(target, Event::ExternalChannel { channel: channel.to_owned() }, now, || admit(target)) else {
            return Ok(Vec::new());
        };
        if let Some(payload) = &payload {
            crate::signals::attach_payload(&mut turn, None, payload.clone());
        }
        Ok(vec![turn])
    }

    /// A worker emits a synchronous, one-way notification. A subscribed
    /// program opts into broadcasts separately from handle-addressed calls.
    /// Never let a refused send become a pending, senderless Host event.
    pub(crate) fn program_signal(
        &mut self,
        caller: &Turn,
        name: &str,
        payload: &Value,
        now: u64,
        model: bool,
    ) -> Vec<Turn> {
        if !matches!(caller.target(), Target::Program(_) | Target::Function(_))
            || !self.can_execute(caller)
            || caller.depth >= 16
            || !self.permits(caller.source, Rights::RUN | Rights::SIGNAL)
            || !crate::signals::payload_within_limits(payload)
        {
            return Vec::new();
        }
        let mut children: Vec<Turn> = self.signal_subscribers(name).into_iter().filter_map(|to| {
            // A builtin consumes the arguments as a device operation. Require
            // the same live device rights and revocable grant as a direct send.
            // Let fire_config diagnose unavailable targets, including stale pins.
            if matches!(self.target(to), Some(Target::Kernel(_))) {
                return self.deliver_checked(caller, to, now,
                    Delivery::Named(name, Some(payload)), |_, _| true, || model);
            }
            let event = Event::Signal { name: name.to_owned() };
            let mut child = self.fire_config(to, event, now, caller.depth + 1, || model, false, None)?;
            Self::record_sender(&mut child, caller.source, Some(payload));
            Some(child)
        }).collect();
        // A signal fans out to Programs, Functions and Kernel builtins alike.
        // Once the sending Program has consumed frame evidence, every child
        // (and through its own sends, every grandchild) inherits the caller's
        // earliest anchor, absolute deadline and issuance generation. An
        // evidence-free Program keeps its ordinary signal path unchanged.
        if caller.has_frame_evidence() {
            let issued_generation = caller.evidence_generation();
            for child in &mut children {
                crate::signals::propagate_caller_evidence(caller, child, issued_generation);
            }
        }
        children
    }

    /// A turn emits a named signal. Every contract instance subscribed to the
    /// name receives one child round, in priority order; each delivery is
    /// authorized on its own.
    pub fn signal_named(
        &mut self,
        caller: &Turn,
        name: &str,
        now: u64,
        allow: impl Fn(Handle, Handle) -> bool,
        admit: impl FnMut() -> bool,
    ) -> Vec<Turn> {
        self.signal_named_with(caller, name, None, now, allow, admit)
            .unwrap_or_default()
    }

    /// `signal_named` with a payload. Every round it starts reads the payload
    /// with `Turn::signal_payload` and the sender with `Turn::caller` and
    /// `Turn::sender`. A payload over the contract's limits is refused with
    /// `Error::Limit` and no round starts.
    pub fn signal_named_with(
        &mut self,
        caller: &Turn,
        name: &str,
        payload: impl Into<Option<Value>>,
        now: u64,
        allow: impl Fn(Handle, Handle) -> bool,
        mut admit: impl FnMut() -> bool,
    ) -> Result<Vec<Turn>, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        let turns = self
            .signal_subscribers(name)
            .into_iter()
            .filter_map(|to| {
                self.deliver_checked(
                    caller,
                    to,
                    now,
                    Delivery::Named(name, payload.as_ref()),
                    &allow,
                    &mut admit,
                )
            })
            .collect();
        Ok(turns)
    }

    /// Truthful named-signal report. Every actual subscriber yields one attempt
    /// with its admission outcome/reason; an empty attempt list means genuinely
    /// no subscriber, while all-refused keeps those attempts and counts. This
    /// sender path does not create pending offers (pending is always 0 here).
    pub fn signal_named_with_report(
        &mut self,
        caller: &Turn,
        name: &str,
        payload: impl Into<Option<Value>>,
        now: u64,
        allow: impl Fn(Handle, Handle) -> bool,
        mut admit: impl FnMut() -> bool,
    ) -> Result<SignalReport, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        let mut allow = allow;
        let mut report = SignalReport::default();
        let subscribers = self.signal_subscribers(name);
        for to in subscribers {
            match self.deliver_checked_traced(
                caller,
                to,
                now,
                Delivery::Named(name, payload.as_ref()),
                &mut allow,
                &mut admit,
            ) {
                Ok(turn) => {
                    report.attempts.push(SignalAttempt::admitted(to));
                    report.turns.push(turn);
                }
                Err(reason) => report.attempts.push(SignalAttempt::refused(to, reason)),
            }
        }
        Ok(report)
    }

    /// Due time is an absolute timestamp. A late host skips missed slots.
    pub fn next_due_us(&self, h: Handle) -> Option<u64> {
        self.lookup(h)?.scheduled_us(h.slot)
    }

    /// Accounted periodic opportunities of one contract-configured instance.
    pub fn tick_ledger(&self, h: Handle) -> Option<TickLedger> {
        let s = self.lookup(h)?;
        let rt = &s.runtime;
        // `Slot::fires` is the aggregate fire count for every source kind.
        // A source hot edit can preserve the periodic ledger while changing
        // to Signal or another event source, so derive the periodic fires
        // from its conservation buckets instead of exposing those event
        // fires as timer ticks.
        let periodic_fires = rt
            .opportunities
            .saturating_sub(rt.ticks_skipped)
            .saturating_sub(rt.ticks_coalesced)
            .saturating_sub(rt.owed_due.len() as u64)
            .saturating_sub(u64::from(rt.trailing_due.is_some()))
            .saturating_sub(u64::from(rt.pending_due.is_some()));
        Some(TickLedger {
            opportunities: rt.opportunities,
            fires: periodic_fires,
            ticks_skipped: rt.ticks_skipped,
            ticks_coalesced: rt.ticks_coalesced,
            ticks_admission_refused: rt.ticks_admission_refused,
            owed_pending: rt.owed_due.len() as u32,
            trailing_pending: rt.trailing_due.is_some(),
            current_pending: rt.pending_due.is_some(),
        })
    }

    /// Take the additive tick-ledger observations produced since the last
    /// drain. The host maps them to `trigger.tick` events.
    pub fn take_tick_events(&mut self) -> Vec<TickEvent> {
        self.tick_events.drain(..).collect()
    }

    /// When the host must start preparing the inputs of the next timer round:
    /// the next deadline minus the largest pre-roll of any block or feed. There
    /// is no pre-roll event without a timer or without a pre-roll.
    pub fn next_pre_roll_us(&self, h: Handle) -> Option<u64> {
        let due = self.next_due_us(h)?;
        let config = self.lookup(h)?.config.as_ref()?;
        let pre_roll = config
            .input
            .blocks
            .iter()
            .map(|b| b.preroll_ms)
            .chain(config.capture.feeds.iter().filter_map(|f| f.window.preroll_ms))
            .max()
            .unwrap_or(0);
        (pre_roll > 0).then(|| due.saturating_sub(ms(pre_roll)))
    }

    /// Call at deadlines even for event-only triggers to reclaim idle slots.
    pub fn expire(&mut self, now: u64) {
        self.clock = self.clock.max(now);
        if let Some(a) = &mut self.admission {
            let _ = a.advance(now);
        }
        let scheduler_slots = self.scheduler_slots.clone();
        for slot in scheduler_slots {
            let s = &self.slots[slot];
            if s.state == State::Vacant {
                continue;
            }
            if s.expiry_us().is_some_and(|expiry| now >= expiry) {
                self.end(slot, Status::Expired, now, true);
            }
        }
    }

    /// Admission is invoked only for eligible LLM calls, including LLM grace turns.
    pub fn trigger(
        &mut self,
        h: Handle,
        event: impl Into<Event>,
        now: u64,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        let event = event.into();
        if self.lookup(h).is_some_and(|s| s.config.is_some()) {
            return self.fire_config(h, event, now, 0, admit_llm, false, None);
        }
        self.fire(h, Some(event), now, 0, admit_llm)
    }

    /// Trusted Host broadcast delivery of a payload-carrying event. Unlike the
    /// synchronous sender paths this has no caller Turn/reply/token, so a
    /// temporarily blocked Condition/Signal/External opportunity may be kept
    /// as at most one latest-wins pending offer and retried by `ready`.
    fn trigger_retaining(
        &mut self,
        h: Handle,
        event: Event,
        payload: Option<&Value>,
        now: u64,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        let mut turn = if self.lookup(h).is_some_and(|s| s.config.is_some()) {
            self.fire_config(h, event, now, 0, admit_llm, true, payload)
        } else {
            self.fire(h, Some(event), now, 0, admit_llm)
        }?;
        if let Some(payload) = payload {
            crate::signals::attach_payload(&mut turn, None, payload.clone());
        }
        Some(turn)
    }

    /// Directed delivery of one Host watcher's FrameChange decision to the
    /// subscriber that actually emitted it. Unlike the generic broadcast
    /// events, a numeric feed id is never an address across Triggers: the
    /// target Handle is checked for a live FrameChange config, the matching
    /// own feed id, and live VIEW+CAPTURE rights before the ordinary
    /// trigger/admission/charge path. Crate-private so callers outside the
    /// trusted host cannot use an arbitrary Handle route.
    pub(crate) fn deliver_frame_change_to(
        &mut self,
        target: Handle,
        event: Event,
        now: u64,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        let Event::FrameChange { feed, .. } = &event else {
            return None;
        };
        let feed = *feed;
        {
            let s = self.lookup(target)?;
            let config = s.config.as_ref()?;
            if config.source.kind != SourceKind::FrameChange
                || config.source.frame_change.as_ref()?.feed != feed
                || !s.rights.contains(Rights::VIEW | Rights::CAPTURE)
            {
                return None;
            }
        }
        self.trigger(target, event, now, admit_llm)
    }

    /// The host resolves a route, checks its ACL and delivers any payload out of band.
    pub fn signal(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        self.signal_with(caller, to, None, now, allow, admit_llm)
            .unwrap_or(None)
    }

    /// `signal` with a payload. The round it starts reads the payload with
    /// `Turn::signal_payload` and the sender with `Turn::caller` and
    /// `Turn::sender`. A payload over the contract's limits is refused with
    /// `Error::Limit` and no round starts.
    pub fn signal_with(
        &mut self,
        caller: &Turn,
        to: Handle,
        payload: impl Into<Option<Value>>,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Result<Option<Turn>, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        if self
            .lookup(to)
            .is_some_and(|s| s.schedule.is_some_and(|p| p.region.is_some()))
        {
            return Ok(None);
        }
        if caller.executor_only() {
            return Ok(None);
        }
        Ok(self.deliver_signal_with(caller, to, now, payload.as_ref(), allow, admit_llm))
    }

    /// Directed Handle signal with a truthful one-attempt receipt. Preserves the
    /// existing `signal_with` success/None API; callers that need per-attempt
    /// reasons use this report instead of guessing from an empty Option.
    pub fn signal_with_report(
        &mut self,
        caller: &Turn,
        to: Handle,
        payload: impl Into<Option<Value>>,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Result<SignalReport, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        Ok(self.directed_report(caller, to, now, Delivery::Directed(payload.as_ref()), allow, admit_llm))
    }

    /// A directed macro signal after checking the step and target grant.
    pub(crate) fn signal_via_host(
        &mut self,
        caller: &Turn,
        to: Handle,
        payload: Value,
        now: u64,
        model: bool,
    ) -> Result<SignalReport, crate::tools::Error> {
        let payload = checked_payload(payload)?;
        Ok(self.directed_report(caller, to, now, Delivery::HostRoute(payload.as_ref()), |_, _| true, || model))
    }

    fn directed_report(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        delivery: Delivery<'_>,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> SignalReport {
        let mut report = SignalReport::default();
        if self
            .lookup(to)
            .is_some_and(|s| s.schedule.is_some_and(|p| p.region.is_some()))
        {
            report.attempts.push(SignalAttempt::refused(to, "unroutable_region"));
            return report;
        }
        if caller.executor_only() {
            report.attempts.push(SignalAttempt::refused(to, "executor_only"));
            return report;
        }
        let mut allow_once = Some(allow);
        let mut allow_fn = |source: Handle, target: Handle| {
            allow_once.take().expect("allow called once")(source, target)
        };
        let mut admit_once = Some(admit_llm);
        let mut admit_fn = || admit_once.take().expect("admit called once")();
        match self.deliver_checked_traced(
            caller,
            to,
            now,
            delivery,
            &mut allow_fn,
            &mut admit_fn,
        ) {
            Ok(turn) => {
                report.attempts.push(SignalAttempt::admitted(to));
                report.turns.push(turn);
            }
            Err(reason) => report.attempts.push(SignalAttempt::refused(to, reason)),
        }
        report
    }

    pub(crate) fn deliver_signal(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        self.deliver_checked(
            caller,
            to,
            now,
            Delivery::Directed(None),
            allow,
            admit_llm,
        )
    }

    pub(crate) fn deliver_signal_with(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        payload: Option<&Value>,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        self.deliver_checked(
            caller,
            to,
            now,
            Delivery::Directed(payload),
            allow,
            admit_llm,
        )
    }

    /// Existing Option API plus a precise not-started reason for the sender
    /// receipt. Admission refusals use the kernel's recorded reason; the other
    /// gates are classified from live state without granting anything.
    fn deliver_checked_traced<A: FnMut(Handle, Handle) -> bool, D: FnMut() -> bool>(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        delivery: Delivery<'_>,
        allow: &mut A,
        admit: &mut D,
    ) -> Result<Turn, String> {
        if caller.has_frame_evidence()
            && caller.action_deadline_us().is_some_and(|deadline| now >= deadline)
        {
            return Err("stale_frame_evidence".to_owned());
        }
        let allowed = std::cell::Cell::new(true);
        let refused_before = self.admission_charges().1;
        let turn = self.deliver_checked(
            caller,
            to,
            now,
            delivery,
            |source, target| {
                let ok = allow(source, target);
                allowed.set(ok);
                ok
            },
            || admit(),
        );
        if let Some(turn) = turn {
            return Ok(turn);
        }
        if !self.can_execute(caller) {
            return Err("sender_not_authorized".to_owned());
        }
        if caller.depth >= 16 {
            return Err("depth_limit".to_owned());
        }
        if !self.permits(caller.source, Rights::SIGNAL) {
            return Err("signal_right_missing".to_owned());
        }
        if !allowed.get() {
            return Err("unauthorized".to_owned());
        }
        if self.admission_charges().1 > refused_before {
            if let Some(reason) = self
                .admission
                .as_ref()
                .and_then(|admission| admission.last_refusal(to))
            {
                return Err(reason.reason().to_owned());
            }
            return Err("admission_refused".to_owned());
        }
        Err(self.delivery_failure_reason(caller, to, now, matches!(delivery, Delivery::HostRoute(_))))
    }

    fn delivery_failure_reason(&self, caller: &Turn, to: Handle, now: u64, via_host: bool) -> String {
        let Some(slot) = self.lookup(to) else {
            return "target_unavailable".to_owned();
        };
        if slot.stopped {
            return "stopped".to_owned();
        }
        let Some(config) = slot.config.as_ref() else {
            return "not_running".to_owned();
        };
        if config.source.kind != SourceKind::Signal || config.source.signal.is_none() {
            return "not_signal_subscriber".to_owned();
        }
        if config.limits.expires_at_us.is_some_and(|expires| now >= expires) {
            return "expired".to_owned();
        }
        if halted(slot) {
            return "halted".to_owned();
        }
        if exhausted(slot) || single_round(slot) {
            return "exhausted".to_owned();
        }
        if slot.state != State::Running {
            return "not_running".to_owned();
        }
        if self.target_of(config).is_none() {
            return "target_unavailable".to_owned();
        }
        if !slot.rights.contains(Rights::FIRE) {
            return "revoked".to_owned();
        }
        if (slot.active as u32) >= config.effective_max_inflight() {
            return "inflight_cap".to_owned();
        }
        if let Some(target) = self.target(to)
            && target.named()
        {
            let Some(caller_slot) = self.lookup(caller.source) else {
                return "sender_not_authorized".to_owned();
            };
            if let Target::Kernel(bounds) = target
                && !caller_slot.rights.contains(bounds.rights())
            {
                return "unauthorized".to_owned();
            }
            let entry = caller_slot.grants.iter().find(|(granted, _)| *granted == target);
            if !entry.map_or(via_host, |(_, grant)| grant.token(via_host).is_some()) {
                return "grant_missing".to_owned();
            }
        }
        // The same choose path passed; only the host admit closure can still
        // refuse (for example no model configured). Report that exact gate.
        "host_unavailable".to_owned()
    }

    /// One authorized signal delivery. `named` is `None` for the
    /// handle-addressed form, which reaches a contract instance only when its
    /// signal name is `*` or empty. A named signal reaches the instances
    /// subscribed to that name.
    pub(crate) fn deliver_checked(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        delivery: Delivery<'_>,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        if !self.can_execute(caller)
            || caller.depth >= 16
            || !self.permits(caller.source, Rights::SIGNAL)
        {
            return None;
        }
        // Every delivered signal from an evidence-bearing caller carries the
        // inherited absolute deadline. This is the shared gate for directed,
        // named and Macro/LLM host-routed sends, whichever Target they reach.
        if caller.has_frame_evidence()
            && caller.action_deadline_us().is_some_and(|deadline| now >= deadline)
        {
            return None;
        }
        let (named, payload) = match delivery {
            Delivery::Named(name, payload) => (Some(name), payload),
            Delivery::Directed(payload) | Delivery::HostRoute(payload) => (None, payload),
        };
        let s = self.lookup(to)?;
        if !s.accepts_signal(named) || !allow(caller.source, to) {
            return None;
        }
        let configured = s.config.is_some();
        let target = self.target(to)?;
        let token = if target.named() {
            let slot = self.lookup(caller.source)?;
            if let Target::Kernel(b) = target
                && !slot.rights.contains(b.rights())
            {
                return None;
            }
            let via_host = matches!(delivery, Delivery::HostRoute(_));
            match slot.grants.iter().find(|(t, _)| *t == target) {
                Some((_, grant)) => Some(grant.token(via_host)?.clone()),
                None if via_host => None,
                None => return None,
            }
        } else {
            None
        };
        let mut child = if configured {
            let event = Event::Signal {
                name: named.unwrap_or("*").to_owned(),
            };
            self.fire_config(to, event, now, caller.depth + 1, admit, false, None)?
        } else {
            self.fire(to, None, now, caller.depth + 1, admit)?
        };
        // Only an admitted first host call needs a new cancellation fence.
        // A refused delivery leaves the caller's grant table untouched.
        child.grant = if target.named() && token.is_none() {
            let fence = crate::programs::Cancellation::default();
            self.slots[caller.source.slot].grants.push((
                target, crate::entries::CallGrant::Routed(fence.clone()),
            ));
            Some(fence)
        } else {
            token
        };
        Self::record_sender(&mut child, caller.source, payload);
        // A signal child starts from the same inherited minimum evidence as a
        // plain call child. This covers Macro and LLM senders too: if they
        // carry Program-origin evidence, their builtin/Program descendants
        // receive it before any dispatch, and never regain authority through
        // this hop. Evidence-free signals are untouched.
        if caller.has_frame_evidence() {
            crate::signals::propagate_caller_evidence(
                caller,
                &mut child,
                caller.evidence_generation(),
            );
        }
        Some(child)
    }

    fn record_sender(child: &mut Turn, source: Handle, payload: Option<&Value>) {
        // The kernel records who woke the round; the payload cannot name it.
        child.carried = std::sync::Arc::new(crate::Carried {
            inference: child.carried.inference,
            config: child.carried.config.clone(),
            caller: Some(source),
        });
        if let Some(payload) = payload {
            crate::signals::attach_payload(child, Some(source), payload.clone());
        }
    }

    fn fire(
        &mut self,
        h: Handle,
        event: Option<Event>,
        now: u64,
        depth: u8,
        admit: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        self.lookup(h)?;
        let s = &mut self.slots[h.slot];
        let p = s.schedule.as_mut()?;
        if now < p.last {
            return None;
        }
        p.last = now;
        if now >= p.config.expires_us {
            if s.cancellation.is_some() {
                s.cancel();
            } else {
                s.retire();
            }
            return None;
        }
        let grace = event == Some(Event::Grace);
        let mut next_due: Option<u64> = None;
        let opportunity_us = if !grace && matches!(p.config.source, Source::Periodic { .. } | Source::Once { .. }) {
            p.due
        } else {
            now
        };
        if s.paused || s.awaiting.is_some() {
            return None;
        }
        if grace {
            if s.state != State::PendingGrace {
                return None;
            }
        } else {
            if s.state != State::Running || p.remaining == 0 {
                return None;
            }
            match (p.config.source, event) {
                (Source::Once { .. }, Some(Event::Timer)) if now >= p.due => {}
                (Source::Periodic { period_us, .. }, Some(Event::Timer)) if now >= p.due => {
                    let period = period_us.get();
                    next_due = Some(now.saturating_add(period - (now - p.due) % period));
                }
                (Source::Condition { .. }, Some(Event::Condition(value))) => {
                    let rising = value && !p.matched;
                    p.matched = value;
                    if !rising || now < p.due {
                        return None;
                    }
                }
                (Source::External, Some(Event::External)) | (Source::Signal, None) => {}
                _ => return None,
            }
        }
        let mut lane = None;
        if p.config.target == Target::Llm {
            if let Some(a) = &mut self.admission {
                let attempt = match p.config.source {
                    _ if grace => Attempt::Scheduled,
                    Source::Periodic { .. } => Attempt::Periodic,
                    Source::Once { .. } => Attempt::Scheduled,
                    _ => Attempt::Direct,
                };
                lane = Some(a.choose(&self.slots, h, now, attempt)?);
            }
            if !admit() {
                return None;
            }
        }
        let p = self.slots[h.slot].schedule.as_mut()?;
        if let Some(due) = next_due {
            p.due = due;
        }
        if !grace {
            if let Source::Condition { cooldown_us } = p.config.source {
                p.due = now.saturating_add(cooldown_us);
            }
            p.remaining -= 1;
        }
        if matches!(p.config.source, Source::Once { .. }) {
            p.remaining = 0;
        }
        let mut t = self.start(h, grace, now, opportunity_us)?;
        if let (Some(a), Some(lane)) = (&mut self.admission, lane) {
            a.charge(lane, t.sequence);
        }
        t.depth = depth;

        Some(t)
    }

    // ---- contract-configured instances ----

    /// The legacy target a configuration resolves to right now.
    pub(crate) fn target_of(&self, config: &TriggerConfig) -> Option<Target> {
        self.resolve_executor(config.target.executor()?)
    }

    fn resolve_executor(&self, executor: plan::Executor<'_>) -> Option<Target> {
        match executor {
            plan::Executor::Model => Some(Target::Llm),
            plan::Executor::Program(p) => {
                // A pinned version must still be the installed revision's
                // version at fire time: a host that bumped it in place does
                // not let a stale pin start another round.
                if let Some(expected) = p.version {
                    let program = self.programs.get(&p.id)?;
                    if program.version != expected {
                        return None;
                    }
                }
                self.resolve(p.id, &p.function)
            }
            plan::Executor::Macro(m) => Some(Target::Macro {
                id: m.id,
                version: m.version,
            }),
        }
    }

    /// Whether the instance is past its expiry at `now`. A slot that is
    /// neither legacy nor contract-configured counts as expired.
    pub(crate) fn expired_at(&self, h: Handle, now: u64) -> bool {
        match self.lookup(h) {
            Some(s) if s.dispatch.is_some() || s.schedule.is_some() => {
                s.expiry_us().is_some_and(|expiry| now >= expiry)
            }
            Some(_) => true,
            None => true,
        }
    }

    /// The kernel permission bits an instance of this configuration starts with.
    /// `RENEW` only lets a round ask to continue while budget remains: it adds
    /// neither fires nor expiry, and cannot revive an exhausted instance.
    pub(crate) fn instance_rights(config: &TriggerConfig) -> Rights {
        let mut rights = Rights::FIRE | Rights::RENEW | Rights::COMMIT;
        if config.target.kind != TargetKind::Llm {
            rights = rights | Rights::RUN;
        }
        // A change-driven Trigger owns its local raw sampling authority. A
        // dynamically derived instance (tg new/copy/reincarnate) starts with
        // instance_rights rather than the registering operator's Rights::ALL;
        // without these bits its watcher could never start. VIEW/CAPTURE remain
        // independently revocable and are checked at every capture/firing.
        if config.source.kind == SourceKind::FrameChange {
            rights = rights | Rights::VIEW | Rights::CAPTURE;
        }
        rights
    }

    /// Whether an instance with this configuration may exist right now: valid
    /// at `now`, bound to a real target, able to fire, and within the model
    /// quota. `replacing` drops the load of the slot it takes over. `fresh`
    /// says that the instance is a new registration, which has to have a first
    /// timer slot before its expiry; an in-place replacement keeps its phase.
    pub(crate) fn can_admit(
        &mut self,
        config: &TriggerConfig,
        now: u64,
        replacing: Option<Handle>,
        fresh: bool,
    ) -> bool {
        if crate::contract::validate_at(config, now).is_err()
            || self.check_target(config, Self::instance_rights(config)).is_err()
        {
            return false;
        }
        if fresh
            && matches!(config.source.kind, SourceKind::Once | SourceKind::Periodic)
            && first_slot(config, now) >= config.limits.expires_at_us.unwrap_or(u64::MAX)
        {
            return false;
        }
        match &mut self.admission {
            Some(a) => {
                let _ = a.advance(now);
                a.fits_config(&self.slots, config, replacing.map(|h| h.slot), now)
            }
            None => true,
        }
    }

    /// Registration-time target checks: the program is installed, the named
    /// entry exists, the rights fit the program and the entry, and the queue
    /// policy does not exceed the entry ceiling.
    pub(crate) fn check_target(&self, config: &TriggerConfig, rights: Rights) -> Result<Target, TargetError> {
        match config.target.kind {
            TargetKind::Llm => Ok(Target::Llm),
            TargetKind::Program => {
                let p = config.target.program.as_ref().ok_or(TargetError::NoProgram)?;
                if !rights.contains(Rights::RUN) {
                    return Err(TargetError::Rights);
                }
                let program = self
                    .programs
                    .get(&p.id)
                    .ok_or(TargetError::ProgramNotInstalled(p.id))?;
                if let Some(expected) = p.version
                    && program.version != expected
                {
                    return Err(TargetError::ProgramVersion {
                        program: p.id,
                        expected,
                        actual: program.version,
                    });
                }
                if program.dedicated {
                    return Err(TargetError::ProgramDedicated(p.id));
                }
                if !program.limits.rights.contains(rights) {
                    return Err(TargetError::ProgramRights);
                }
                let target = self.resolve(p.id, &p.function).ok_or_else(|| TargetError::EntryNotFound {
                    program: p.id,
                    function: p.function.clone(),
                })?;
                let access = match target {
                    Target::Function(f) => {
                        let entry = &program.entries[f.index].1;
                        if !entry.rights.contains(rights) {
                            return Err(TargetError::EntryRights);
                        }
                        entry.access
                    }
                    // A Kernel Program entry runs on the device rights of the trigger itself.
                    Target::Kernel(b) => {
                        if !rights.contains(b.rights()) {
                            return Err(TargetError::EntryRights);
                        }
                        Access::Concurrent(program.limits.concurrency)
                    }
                    _ => return Err(TargetError::NoProgram),
                };
                if config.target.policy == Policy::Parallel && access == Access::Exclusive {
                    return Err(TargetError::Policy {
                        policy: Policy::Parallel,
                        access,
                    });
                }
                Ok(target)
            }
            TargetKind::Macro => {
                // The kernel does not own the macro registry: publication,
                // version resolution, grants and approval are checked by the
                // host before the invocation starts. The kernel only pins the
                // target in the Turn and requires the executable right.
                let m = config.target.r#macro.as_ref().ok_or(TargetError::NoMacro)?;
                if m.id == 0 {
                    return Err(TargetError::NoMacro);
                }
                if !rights.contains(Rights::RUN) {
                    return Err(TargetError::Rights);
                }
                Ok(Target::Macro { id: m.id, version: m.version })
            }
        }
    }

    fn signal_subscribers(&self, name: &str) -> Vec<Handle> {
        self.subscribers(SourceKind::Signal, Some(name))
    }

    /// Take an instance out of service and record why.
    pub(crate) fn end(&mut self, slot: usize, status: Status, at: u64, cancel: bool) {
        let reason = Self::terminal_reason(status);
        self.discard_pending_offer(slot, at, reason);
        // A terminal instance can never repay CatchUp debt: settle it on
        // the first terminal transition so the aggregate budget and the
        // checkpoint snapshot stop carrying dead owed/owed_due entries. A
        // repeated pass over a Draining or already-terminal slot finds its own
        // recorded status and zero debt, so it neither accounts nor reports
        // twice.
        let (settle_at, settle_reason) = match self.slots.get(slot) {
            Some(s) if s.terminal.is_some() => (
                if s.terminal_at > 0 { s.terminal_at } else { at },
                Self::terminal_reason(s.terminal.unwrap_or(status)),
            ),
            _ => (at, reason),
        };
        self.settle_catch_up_debt_at_terminal(slot, settle_at, settle_reason);
        let s = &mut self.slots[slot];
        // The first reason and its time stand; a later pass over a draining
        // instance does not move them.
        let first = s.terminal.is_none();
        s.mark(status);
        if first {
            s.terminal_at = at;
            if s.config.is_some() {
                s.updated_at_us = at;
            }
        }
        if cancel && s.cancellation.is_some() {
            s.cancel();
        } else {
            s.retire();
        }
    }

    /// Reason reported for a terminal status: the same mapping `end` used for
    /// its pending-offer receipt before terminal CatchUp debt settlement.
    fn terminal_reason(status: Status) -> &'static str {
        match status {
            Status::Expired => "expired",
            Status::Exhausted => "exhausted",
            Status::Revoked => "revoked",
            _ => "stopped",
        }
    }

    /// Settle CatchUp opportunities an instance can no longer repay. Every
    /// owed entry becomes skipped in the ledger (exact count, including the
    /// `recorded = max(owed, owed_due.len())` in-memory count mismatch) and up to
    /// `MAX_TICK_EVENTS_PER_SETTLEMENT` skipped receipts keep their original
    /// due order. Clearing `owed`/`owed_due` releases the aggregate budget and
    /// keeps terminal checkpoint snapshots restorable. Repeated calls are
    /// idempotent because the debt is already gone. `restore_kernel_checked`
    /// rejects non-empty `owed_due` whose length differs from `owed` and
    /// expands an empty legacy list by `owed`; `max` is only a defensive
    /// fallback for an in-memory state that did not pass through restore.
    /// `Kernel::revoke` in lib.rs calls this explicitly when FIRE or an
    /// executable RUN right takes the generation out of service.
    pub(crate) fn settle_catch_up_debt_at_terminal(
        &mut self,
        slot: usize,
        at: u64,
        reason: &'static str,
    ) {
        let kernel = self.id;
        let (generation, receipts) = {
            let Some(s) = self.slots.get_mut(slot) else {
                return;
            };
            if s.config.is_none() {
                return;
            }
            let recorded = u64::from(s.runtime.owed).max(s.runtime.owed_due.len() as u64);
            if recorded == 0 {
                return;
            }
            let retired: Vec<u64> = s.runtime.owed_due.drain(..).collect();
            s.runtime.ticks_skipped = s.runtime.ticks_skipped.saturating_add(recorded);
            s.runtime.owed = 0;
            (s.generation, retired)
        };
        let trigger = Handle {
            kernel,
            slot,
            generation,
        };
        for due in receipts
            .into_iter()
            .take(MAX_TICK_EVENTS_PER_SETTLEMENT as usize)
        {
            self.tick_events.push_back(TickEvent {
                trigger,
                at_us: at,
                opportunity_us: due,
                outcome: "skipped",
                reason: Some(reason),
                merged_into: None,
            });
        }
    }

    /// A parked replacement takes effect once the in-flight rounds have drained.
    pub(crate) fn activate_pending(&mut self, slot: usize) {
        let Some((next, version)) = self.slots[slot].pending.take() else {
            return;
        };
        let now = self.clock;
        self.install_config(slot, next, version, now, true);
    }

    /// Make a configuration effective and emit the change event the difference
    /// calls for: `edited`, `retargeted`, `paused` or `resumed`. A caller that
    /// reported the change itself passes `emit = false`.
    fn install_config(
        &mut self,
        slot: usize,
        next: Arc<TriggerConfig>,
        version: ConfigVersion,
        now: u64,
        emit: bool,
    ) {
        self.discard_pending_offer(slot, now, "config_changed");
        let s = &self.slots[slot];
        let Some(before) = s.config.clone() else {
            return;
        };
        let mut event = ConfigEvent::edited(
            &Snapshot {
                version: s.version,
                at_us: s.updated_at_us,
                by: Actor::Host,
                config: before.clone(),
            },
            &Snapshot {
                version,
                at_us: now,
                by: Actor::Host,
                config: next.clone(),
            },
            diff(&before, &next),
        );
        if before.lifecycle.enabled != next.lifecycle.enabled {
            event.kind = if next.lifecycle.enabled {
                ConfigEventKind::Resumed
            } else {
                ConfigEventKind::Paused
            };
        }
        let source_changed = before.source != next.source;
        if !source_changed
            && before.schedule.missed == Missed::CatchUp
            && next.schedule.missed != Missed::CatchUp
        {
            self.settle_catch_up_debt_for_policy(slot, &next, now);
        }
        if source_changed {
            // An earlier completion may already have queued a confirmation.
            // Retire it only when the watcher becomes effective. A parked edit
            // can still be withdrawn while another round owns a permit.
            let s = &mut self.slots[slot];
            if next.source.kind == SourceKind::FrameChange && s.state == State::PendingGrace {
                s.state = State::Running;
            }
        }
        if source_changed {
            // Settle the old runtime's pending opportunities before the new
            // source replaces its schedule, so rearm never loses ledger debt.
            self.rearm_source(slot, &next, now);
        }
        let s = &mut self.slots[slot];
        let mut missing_run = false;
        if before.target.kind != next.target.kind {
            // A local target owns a cancellation token, a model target does not.
            s.cancellation = (next.target.kind != TargetKind::Llm).then(Default::default);
            // RUN follows the target kind: a program or macro target holds it,
            // a model target does not carry an executable right. Other bits and
            // their revocations stay as they are.
            if next.target.kind == TargetKind::Llm {
                s.rights.0 &= !Rights::RUN.0;
            } else {
                if s.run_revoked {
                    missing_run = !s.rights.contains(Rights::RUN);
                } else {
                    s.rights.0 |= Rights::RUN.0;
                }
            }
        }
        s.updated_at_us = now;
        self.publish_config(slot, next, version);
        if emit {
            self.record_config_event(event);
        }
        if missing_run {
            // A model slot whose parked program replacement needs RUN cannot
            // execute it after RUN was revoked during the drain. End the
            // generation instead of letting the old target restart or handing
            // the revoked right back to the new one.
            {
                let s = &mut self.slots[slot];
                s.mark(Status::Revoked);
                s.stop();
            }
            self.settle_catch_up_debt_at_terminal(slot, now, "revoked");
        }
        self.rebind(slot);
        self.rebuild_scheduler_partitions();
    }

    /// Settle the pending opportunities of the old runtime and re-arm the
    /// schedule for a replacement source. `arm` replaces the whole runtime, so
    /// without this every previously recorded opportunity still in `owed`,
    /// `pending_due` or `trailing_due` would silently vanish while `fires`
    /// stayed on the slot, breaking the tick-ledger conservation.
    ///
    /// A source replacement resets `base`/`tick`; dues from the old window are
    /// not moved into the new period. Skip and CatchUp (and any non-periodic
    /// replacement, which has no periodic window left) settle every retired
    /// opportunity as `skipped`; Coalesce settles them as `coalesced` into the
    /// new source's first due. Receipts carry `config_changed` and the same
    /// 128-event settlement bound as the missed-policy settlement. Cumulative
    /// tick and event counters plus the monotonic `last` guard survive; the
    /// new source supplies base/tick/matched/cooldown/spent.
    fn rearm_source(&mut self, slot: usize, next: &TriggerConfig, now: u64) {
        let kernel = self.id;
        let (generation, receipts, outcome, merged_into) = {
            let s = &mut self.slots[slot];
            let generation = s.generation;
            let rt = &mut s.runtime;
            let history = ReArmHistory::capture(rt);
            let recorded_owed = u64::from(rt.owed).max(rt.owed_due.len() as u64);
            let mut retired: Vec<u64> = rt.owed_due.drain(..).collect();
            // A legacy checkpoint may carry `owed` without entries; materialize
            // the same base fallback the restore path uses so every counted
            // opportunity still receives an outcome.
            while (retired.len() as u64) < recorded_owed {
                retired.push(rt.base);
            }
            if let Some(due) = rt.pending_due.take() {
                retired.push(due);
            }
            if let Some(due) = rt.trailing_due.take() {
                retired.push(due);
            }
            retired.sort_unstable();
            rt.owed = 0;
            let new_first_due = tick_due(
                slot,
                generation,
                jitter_span(&next.source),
                first_slot(next, now),
                0,
            );
            let coalesce = next.source.kind == SourceKind::Periodic
                && next.schedule.missed == Missed::Coalesce;
            let count = retired.len() as u64;
            let (outcome, merged_into, skipped, coalesced) = if coalesce {
                ("coalesced", Some(new_first_due), 0, count)
            } else {
                ("skipped", None, count, 0)
            };
            arm(next, now, rt);
            history.restore(rt, skipped, coalesced);
            (generation, retired, outcome, merged_into)
        };
        let trigger = Handle {
            kernel,
            slot,
            generation,
        };
        for due in receipts
            .into_iter()
            .take(MAX_TICK_EVENTS_PER_SETTLEMENT as usize)
        {
            self.tick_events.push_back(TickEvent {
                trigger,
                at_us: now,
                opportunity_us: due,
                outcome,
                reason: Some("config_changed"),
                merged_into,
            });
        }
    }

    /// A hot edit away from CatchUp, with the source unchanged, must not leave
    /// CatchUp debt in a runtime that its own checkpoint validation refuses to
    /// restore. Settle the retired opportunities under the new policy with
    /// exact ledger counts; the observation queue uses the same 128-event
    /// bound as a late tick. A source replacement instead settles every
    /// pending bucket in `rearm_source` while keeping cumulative counters.
    fn settle_catch_up_debt_for_policy(
        &mut self,
        slot: usize,
        next: &TriggerConfig,
        now: u64,
    ) {
        let kernel = self.id;
        let (generation, receipts, outcome, merged_into) = {
            let s = &mut self.slots[slot];
            let Some(active) = s.config.as_ref() else {
                return;
            };
            if active.schedule.missed != Missed::CatchUp || next.schedule.missed == Missed::CatchUp {
                return;
            }
            let recorded = u64::from(s.runtime.owed).max(s.runtime.owed_due.len() as u64);
            let retired: Vec<u64> = s.runtime.owed_due.drain(..).collect();
            let (outcome, merged_into, receipts) = match next.schedule.missed {
                Missed::Skip => {
                    s.runtime.ticks_skipped = s.runtime.ticks_skipped.saturating_add(recorded);
                    ("skipped", None, retired)
                }
                Missed::Coalesce => {
                    // Coalesce keeps at most one pending trailing opportunity.
                    // When that opportunity is newly set from this debt, the
                    // newest retired due stays pending and only the remaining
                    // `recorded - 1` are coalesced. If it merges into an older
                    // pending trailing due, that trailing is superseded and
                    // every retired due is coalesced. If it merges into an
                    // existing newer trailing due, all of them are coalesced
                    // into the retained value. Only coalesced opportunities
                    // receive a receipt; the retained trailing fires later or
                    // is absorbed into a fresh tick with its own receipt.
                    let existing = s.runtime.trailing_due;
                    let newest = retired.last().copied();
                    let mut receipts: Vec<u64> = Vec::new();
                    let (retained, coalesced) = match (existing, newest) {
                        (Some(old), Some(last)) if last > old => {
                            receipts.push(old);
                            receipts.extend(retired[..retired.len() - 1].iter().copied());
                            (Some(last), recorded)
                        }
                        (Some(old), Some(_)) => {
                            receipts.extend(retired.iter().copied());
                            (Some(old), recorded)
                        }
                        (Some(old), None) => (Some(old), recorded),
                        (None, Some(_)) => {
                            receipts.extend(retired[..retired.len() - 1].iter().copied());
                            (newest, recorded.saturating_sub(1))
                        }
                        (None, None) => (None, recorded),
                    };
                    s.runtime.ticks_coalesced = s.runtime.ticks_coalesced.saturating_add(coalesced);
                    s.runtime.trailing_due = retained;
                    ("coalesced", retained, receipts)
                }
                Missed::CatchUp => unreachable!("the caller checked the new policy"),
            };
            s.runtime.owed = 0;
            (s.generation, receipts, outcome, merged_into)
        };
        let trigger = Handle { kernel, slot, generation };
        for due in receipts
            .into_iter()
            .take(MAX_TICK_EVENTS_PER_SETTLEMENT as usize)
        {
            self.tick_events.push_back(TickEvent {
                trigger,
                at_us: now,
                opportunity_us: due,
                outcome,
                reason: Some("config_changed"),
                merged_into,
            });
        }
    }

    /// Apply the current limit after an edit or completion. Keep the last
    /// permit alive until it returns. A fire-only stop retains its slot.
    pub(super) fn settle_fire_limit(&mut self, slot: usize, now: u64) -> Option<crate::Outcome> {
        let s = &self.slots[slot];
        if s.stopped || matches!(s.state, State::Vacant | State::Draining) {
            return None;
        }
        let spent = exhausted(s);
        if !spent && !single_round(s) {
            return None;
        }
        if s.active > 0 {
            return Some(crate::Outcome::Stale);
        }
        if spent {
            self.end(slot, Status::Exhausted, now, false);
        } else {
            self.slots[slot].stop();
            self.settle_catch_up_debt_at_terminal(slot, now, "stopped");
        }
        Some(crate::Outcome::Stopped)
    }

    /// Completion of a round of a contract-configured instance. A
    /// `config.lifecycle.grace` confirmation round has already been charged by
    /// `fire_config`, so `spent`/`single_round` bind it like any other round;
    /// only the one free `Event::Grace` confirmation after silence is exempt.
    pub(crate) fn complete_config(&mut self, turn: Turn, decision: Option<crate::Decision>) -> crate::Outcome {
        use crate::{Decision, Outcome};
        let slot = turn.source.slot;
        let s = &self.slots[slot];
        // A stopped instance starts nothing any more, not even a Grace round;
        // the round in flight simply ends.
        if s.stopped {
            return Outcome::Continued;
        }
        let stale = s.latest_decision >= turn.sequence
            || (turn.grace && s.state != State::InGrace)
            || (!turn.grace && s.state != State::Running);
        // An older turn can be the last permit to return while a newer
        // decision has already queued Grace. Its decision stays stale.
        let limit = self.settle_fire_limit(slot, self.clock);
        if stale {
            return Outcome::Stale;
        }
        if let Some(outcome) = limit {
            return outcome;
        }
        if decision.is_none() && !turn.grace {
            return Outcome::Continued;
        }
        let s = &mut self.slots[slot];
        s.latest_decision = turn.sequence;
        match decision {
            Some(Decision::Renew) if s.rights.contains(Rights::RENEW) => {
                s.state = State::Running;
                Outcome::Continued
            }
            Some(Decision::Silent) if !turn.grace => {
                // Interpret silence under the policy the round actually saw.
                // A hot edit or the last permit returned during drain may
                // already have installed a different configuration.
                let continues = turn.config().is_some_and(|fired| {
                    fired.lifecycle.renew_mode == RenewMode::Auto
                        || fired.source.kind == SourceKind::FrameChange
                });
                // A completed change needs no confirmation. A newly installed
                // watcher must likewise wait for a real change or anchor.
                if continues || s.config.as_ref().is_some_and(|c| c.source.kind == SourceKind::FrameChange) {
                    Outcome::Continued
                } else {
                    s.state = State::PendingGrace;
                    Outcome::ScheduleGrace
                }
            }
            // Renewal was asked for without the right to renew.
            Some(Decision::Renew) => {
                self.end(slot, Status::Revoked, self.clock, false);
                Outcome::Stopped
            }
            _ => {
                s.stop();
                self.settle_catch_up_debt_at_terminal(slot, self.clock, "stopped");
                Outcome::Stopped
            }
        }
    }

    /// Start one round of a contract-configured instance.
    fn fire_config(
        &mut self,
        h: Handle,
        event: Event,
        now: u64,
        depth: u8,
        admit: impl FnOnce() -> bool,
        retain: bool,
        payload: Option<&Value>,
    ) -> Option<Turn> {
        // A Host broadcast fresh event that terminates before any pending can
        // be created still has to balance the event ledger with a visible drop.
        // Sender/voice/legacy calls (retain=false) keep their original paths.
        let fresh_broadcast = retain && event_identity(&event).is_some();
        if self.lookup(h).is_none() {
            return None;
        }
        if self.slots[h.slot].stopped {
            if fresh_broadcast {
                drop_fresh_event_slot(&mut self.slots[h.slot], h, now, &event, "stopped", &mut self.event_notices);
            }
            return None;
        }
        let slot = self.lookup(h)?;
        let config = slot.config.clone()?;
        let plan = slot.dispatch?;
        self.clock = self.clock.max(now);
        if plan.lifetime.expires_at_us.is_some_and(|e| now >= e) {
            if fresh_broadcast {
                drop_fresh_event_slot(&mut self.slots[h.slot], h, now, &event, "expired", &mut self.event_notices);
            }
            self.end(h.slot, Status::Expired, now, true);
            return None;
        }
        if self.target_of(&config).is_none() {
            if fresh_broadcast {
                drop_fresh_event_slot(&mut self.slots[h.slot], h, now, &event, "target_unavailable", &mut self.event_notices);
            }
            let reason = match config.target.program.as_ref() {
                Some(p) if p.version.is_some() => match self.programs.get(&p.id) {
                    Some(program) if Some(program.version) != p.version => format!(
                        "program {} is version {}, the trigger pins version {}",
                        p.id,
                        program.version,
                        p.version.unwrap_or_default()
                    ),
                    _ => "the target entry is not exported".to_string(),
                },
                _ => "the target entry is not exported".to_string(),
            };
            self.slots[h.slot].last_error = Some(reason);
            return None;
        }
        let outstanding_catch_up = outstanding_catch_up_debt(&self.slots);
        let mut tick_event_budget = MAX_TICK_EVENTS_PER_SETTLEMENT as usize;
        let s = &mut self.slots[h.slot];
        if now < s.runtime.last {
            if fresh_broadcast {
                drop_fresh_event_slot(s, h, now, &event, "clock", &mut self.event_notices);
            }
            return None;
        }
        s.runtime.last = now;
        if halted(s) {
            if fresh_broadcast {
                drop_fresh_event_slot(s, h, now, &event, "stopped", &mut self.event_notices);
            }
            return None;
        }
        // Two different confirmations share the `Turn::is_grace` marking. The
        // one-shot `Event::Grace` after silence is free; a source event on a
        // `config.lifecycle.grace` confirmation instance is a charged round.
        let silent_grace = event == Event::Grace;
        let confirmation = silent_grace || plan.lifetime.grace;
        let charged = !silent_grace;
        // Reaching the in-flight ceiling stops emission unless the Trigger's
        // selected missed policy accounts for the tick. A follow=true model
        // Trigger additionally waits for its one leader: a second same-base
        // sibling would only be stale-aborted at commit.
        let capped = plan.capped(s.active);
        let follow_blocked = plan.waits_for_prefix(s.active);
        let mut opportunity_us = now;
        let mut periodic_fresh = false;
        let mut periodic_owed = false;
        let mut periodic_trailing = false;
        let mut event_source: Option<&'static str> = None;
        let mut event_superseded = 0u32;
        let mut cooldown = None;
        if silent_grace {
            if !grace_schedulable(s) {
                return None;
            }
        } else {
            if s.state != State::Running || exhausted(s) || single_round(s) {
                if fresh_broadcast {
                    let reason = if exhausted(s) || single_round(s) { "exhausted" } else { "stopped" };
                    drop_fresh_event_slot(s, h, now, &event, reason, &mut self.event_notices);
                }
                return None;
            }
            match config.source.kind {
                SourceKind::Once => {
                    if event != Event::Timer || now < s.runtime.base || capped {
                        return None;
                    }
                }
                SourceKind::Periodic => {
                    if event != Event::Timer {
                        return None;
                    }
                    let nominal_due = due_of(h.slot, s, &config);
                    if nominal_due <= now {
                        // Record this opportunity exactly once. An admission
                        // refusal leaves it pending for the next retry.
                        if s.runtime.pending_due != Some(nominal_due) {
                            s.runtime.pending_due = Some(nominal_due);
                            s.runtime.opportunities = s.runtime.opportunities.saturating_add(1);
                        }
                        if follow_blocked || capped {
                            let reason = if follow_blocked { "follow_dependency" } else { "inflight_cap" };
                            let index = h.slot;
                            let generation = s.generation;
                            advance_periodic_blocked(
                                index,
                                generation,
                                h,
                                s,
                                &config,
                                reason,
                                TickSettlement {
                                    now,
                                    outstanding_catch_up,
                                    event_budget: tick_event_budget,
                                    events: &mut self.tick_events,
                                },
                            );
                            return None;
                        }
                        opportunity_us = s.runtime.pending_due.unwrap_or(nominal_due);
                        periodic_fresh = true;
                    } else if let Some(due) = s.runtime.owed_due.front().copied() {
                        // Catch-up debt keeps its original opportunity and
                        // waits for its own ceiling/dependency to clear; the
                        // pending debt is never consumed by a later tick.
                        if capped || follow_blocked {
                            return None;
                        }
                        opportunity_us = due;
                        periodic_owed = true;
                    } else if let Some(due) = s.runtime.trailing_due {
                        if capped || follow_blocked {
                            return None;
                        }
                        opportunity_us = due;
                        periodic_trailing = true;
                    } else {
                        return None;
                    }
                }
                SourceKind::Condition => {
                    let (name, value) = match &event {
                        Event::ConditionNamed { name, value } => (name.as_str(), *value),
                        Event::Condition(value) => ("", *value),
                        _ => return None,
                    };
                    let spec = config.source.condition.as_ref()?;
                    if !(if name.is_empty() {
                        matches_unnamed(&spec.r#ref)
                    } else {
                        matches_name(&spec.r#ref, name)
                    }) {
                        return None;
                    }
                    let previous = s.runtime.matched.replace(value);
                    let edge = match spec.edge {
                        Edge::Rising => value && !previous.unwrap_or(false),
                        Edge::Falling => !value && previous.unwrap_or(true),
                        Edge::Both => previous.is_some_and(|p| p != value),
                    };
                    // A pending Rising/Falling edge is valid only while the
                    // condition still holds its observed value. Reverting it is
                    // terminal (one dropped receipt), not a new opportunity.
                    if retain && let Some(pending) = s.runtime.pending_offer.as_ref() {
                        let pending_value = match &pending.event {
                            Event::ConditionNamed { value, .. } | Event::Condition(value) => Some(*value),
                            _ => None,
                        };
                        let reverted = pending_value.is_some_and(|pending_value| match spec.edge {
                            Edge::Rising => !value && pending_value,
                            Edge::Falling => value && !pending_value,
                            Edge::Both => false,
                        });
                        if reverted {
                            drop_pending_slot(s, h, now, "condition_reverted", &mut self.event_notices);
                        }
                    }
                    if !edge || now < s.runtime.cooldown_until {
                        return None;
                    }
                    event_source = Some("condition");
                    cooldown = Some(now.saturating_add(ms(spec.cooldown_ms)));
                }
                SourceKind::Signal => {
                    let Event::Signal { name } = &event else {
                        return None;
                    };
                    if !matches_name(&config.source.signal.as_ref()?.name, name) {
                        return None;
                    }
                    event_source = Some("signal");
                }
                SourceKind::External => {
                    let channel = match &event {
                        Event::ExternalChannel { channel } => {
                            matches_name(&config.source.external.as_ref()?.channel, channel)
                        }
                        Event::External => matches_unnamed(&config.source.external.as_ref()?.channel),
                        _ => return None,
                    };
                    if !channel {
                        return None;
                    }
                    event_source = Some("external");
                }
                SourceKind::FrameChange => {
                    let Event::FrameChange { feed, .. } = &event else { return None; };
                    let spec = config.source.frame_change.as_ref()?;
                    // A directed watcher event still requires the live VIEW and
                    // CAPTURE rights at firing time. Revoked/expired/paused
                    // instances must not be started or charged by a stale event.
                    if spec.feed != *feed
                        || capped
                        || !s.rights.contains(Rights::VIEW | Rights::CAPTURE)
                    {
                        return None;
                    }
                }
            }
        }
        if let Some(_source) = event_source {
            let s = &mut self.slots[h.slot];
            if retain {
                s.runtime.event_offered = s.runtime.event_offered.saturating_add(1);
                event_superseded = merge_pending_slot(s, h, now, &mut self.event_notices);
            }
            if capped {
                if retain {
                    let deadline_us = s.event_deadline(now);
                    s.runtime.pending_offer = Some(PendingOffer {
                        event: event.clone(),
                        payload: payload.cloned(),
                        opportunity_us: now,
                        first_refused_us: now,
                        attempts: 0,
                        last_reason: "inflight_cap",
                        version: s.version.get(),
                        deadline_us,
                        superseded: event_superseded,
                    });
                }
                return None;
            }
        }
        let mut lane = None;
        if config.target.kind == TargetKind::Llm {
            if let Some(a) = &mut self.admission {
                let attempt = if charged && config.source.kind == SourceKind::Periodic {
                    Attempt::Periodic
                } else if event_source.is_some() && !retain {
                    Attempt::Direct
                } else {
                    Attempt::Scheduled
                };
                match a.choose(&self.slots, h, now, attempt) {
                    Some(l) => lane = Some(l),
                    None => {
                        if event_source.is_some() {
                            let reason = a.last_refusal(h).map_or("admission_refused", |r| r.reason());
                            if retain {
                                let s = &mut self.slots[h.slot];
                                let deadline_us = s.event_deadline(now);
                                s.runtime.pending_offer = Some(PendingOffer {
                                    event: event.clone(),
                                    payload: payload.cloned(),
                                    opportunity_us: now,
                                    first_refused_us: now,
                                    attempts: 1,
                                    last_reason: reason,
                                    version: s.version.get(),
                                    deadline_us,
                                    superseded: event_superseded,
                                });
                            }
                            // Event sources have their own event ledger; never
                            // emit a Periodic tick admission_wait for them.
                            return None;
                        }
                        // Global admission refused: the Periodic opportunity
                        // stays pending and due; the host retries at refund.
                        let rt = &mut self.slots[h.slot].runtime;
                        rt.ticks_admission_refused = rt.ticks_admission_refused.saturating_add(1);
                        self.tick_events.push_back(TickEvent {
                            trigger: h,
                            at_us: now,
                            opportunity_us,
                            outcome: "admission_wait",
                            reason: Some("global_admission"),
                            merged_into: None,
                        });
                        return None;
                    }
                }
            }
            if !admit() {
                if event_source.is_some() {
                    if retain {
                        let s = &mut self.slots[h.slot];
                        let deadline_us = s.event_deadline(now);
                        s.runtime.pending_offer = Some(PendingOffer {
                            event: event.clone(),
                            payload: payload.cloned(),
                            opportunity_us: now,
                            first_refused_us: now,
                            attempts: 1,
                            last_reason: "host_unavailable",
                            version: s.version.get(),
                            deadline_us,
                            superseded: event_superseded,
                        });
                        drop_pending_slot(s, h, now, "host_unavailable", &mut self.event_notices);
                    }
                    return None;
                }
                // Not an admission refusal: the host cannot start this round.
                // A fresh Periodic instant follows the selected missed policy;
                // a queued owed/trailing item simply waits for a live host.
                if charged && config.source.kind == SourceKind::Periodic && periodic_fresh {
                    let index = h.slot;
                    let generation = self.slots[h.slot].generation;
                    advance_periodic_blocked(
                        index,
                        generation,
                        h,
                        &mut self.slots[h.slot],
                        &config,
                        "host_unavailable",
                        TickSettlement {
                            now,
                            outstanding_catch_up,
                            event_budget: tick_event_budget,
                            events: &mut self.tick_events,
                        },
                    );
                }
                return None;
            }
        }
        // The round is admitted: commit what the source consumed.
        let s = &mut self.slots[h.slot];
        s.updated_at_us = now;
        // Source events commit fire/cooldown only after start() actually
        // succeeds below; a failed start must not count as a fire or start a
        // cooldown while the ledger records one dropped offer.
        if charged && event_source.is_none() {
            if let Some(until) = cooldown {
                s.runtime.cooldown_until = until;
            }
            if config.source.kind == SourceKind::Periodic {
                if periodic_fresh {
                    if let Some(due) = s.runtime.pending_due.take() {
                        opportunity_us = due;
                    }
                    if config.schedule.missed == Missed::Coalesce
                        && let Some(previous) = s.runtime.trailing_due.take()
                    {
                        // A fresh Coalesce tick supersedes any older trailing
                        // opportunity still waiting for its ceiling or
                        // dependency. Account and report it once here instead
                        // of letting a later pass start it as a second round.
                        s.runtime.ticks_coalesced = s.runtime.ticks_coalesced.saturating_add(1);
                        self.tick_events.push_back(TickEvent {
                            trigger: h,
                            at_us: now,
                            opportunity_us: previous,
                            outcome: "coalesced",
                            reason: Some("host_lag"),
                            merged_into: Some(opportunity_us),
                        });
                        tick_event_budget = tick_event_budget.saturating_sub(1);
                    }
                    let index = h.slot;
                    let generation = s.generation;
                    advance_periodic_after_fire(
                        index,
                        generation,
                        h,
                        s,
                        &config,
                        TickSettlement {
                            now,
                            outstanding_catch_up,
                            event_budget: tick_event_budget,
                            events: &mut self.tick_events,
                        },
                    );
                } else if periodic_owed {
                    if let Some(due) = s.runtime.owed_due.pop_front() {
                        opportunity_us = due;
                        s.runtime.owed = s.runtime.owed_due.len() as u32;
                    }
                } else if periodic_trailing {
                    if let Some(due) = s.runtime.trailing_due.take() {
                        opportunity_us = due;
                    }
                }
            }
            if config.source.kind == SourceKind::Once {
                opportunity_us = s.runtime.base;
                s.runtime.spent = true;
            }
            s.fires += 1;
            s.last_fire_us = Some(now);
        }
        let mut t = match self.start(h, confirmation, now, opportunity_us) {
            Some(turn) => turn,
            None => {
                // The fresh offer was already counted as offered and any older
                // pending was merged/cleared before admission. If the final
                // start unexpectedly refuses, it is a terminal dropped offer
                // (never a silent conservation hole).
                if retain && event_source.is_some() {
                    let slot = &mut self.slots[h.slot];
                    let deadline_us = slot.event_deadline(now);
                    let offer = PendingOffer {
                        event: event.clone(),
                        payload: None,
                        opportunity_us,
                        first_refused_us: now,
                        attempts: 1,
                        last_reason: "start_failed",
                        version: slot.version.get(),
                        deadline_us,
                        superseded: event_superseded,
                    };
                    record_dropped_offer(slot, h, now, &offer, "start_failed", &mut self.event_notices);
                }
                return None;
            }
        };
        if charged && event_source.is_some() {
            let s = &mut self.slots[h.slot];
            if let Some(until) = cooldown {
                s.runtime.cooldown_until = until;
            }
            s.fires += 1;
            s.last_fire_us = Some(now);
        }
        if retain && event_source.is_some() {
            let rt = &mut self.slots[h.slot].runtime;
            rt.event_admitted = rt.event_admitted.saturating_add(1);
        }
        if let (Some(a), Some(lane)) = (&mut self.admission, lane) {
            a.charge(lane, t.sequence);
        }
        t.depth = depth;
        Some(t)
    }

    /// Retry the one bounded pending broadcast offer under exactly the same
    /// target/ceiling/admission/rights checks as a fresh arrival. It never
    /// refreshes opportunity_us, never adds a periodic tick, and a successful
    /// start charges one lane/fire once.
    fn retry_pending_event(
        &mut self,
        h: Handle,
        now: u64,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        let slot = self.lookup(h)?;
        let config = slot.config.clone()?;
        let plan = slot.dispatch?;
        let pending = slot.runtime.pending_offer.clone()?;
        if pending.version != self.slots[h.slot].version.get() {
            self.discard_pending_offer(h.slot, now, "config_changed");
            return None;
        }
        if plan.lifetime.expires_at_us.is_some_and(|e| now >= e) {
            self.discard_pending_offer(h.slot, now, "expired");
            return None;
        }
        if now > pending.deadline_us {
            self.discard_pending_offer(h.slot, now, "pending_expired");
            return None;
        }
        if self.target_of(&config).is_none() {
            self.discard_pending_offer(h.slot, now, "target_unavailable");
            return None;
        }
        let (is_exhausted, is_single, is_running, is_halted, has_fire, active) = {
            let s = self.lookup(h)?;
            (
                exhausted(s),
                single_round(s),
                s.state == State::Running,
                halted(s),
                s.rights.contains(Rights::FIRE),
                s.active,
            )
        };
        if is_exhausted || is_single {
            self.discard_pending_offer(h.slot, now, "exhausted");
            return None;
        }
        if !is_running {
            self.discard_pending_offer(h.slot, now, "stopped");
            return None;
        }
        if is_halted {
            self.discard_pending_offer(h.slot, now, "stopped");
            return None;
        }
        if !has_fire {
            self.discard_pending_offer(h.slot, now, "revoked");
            return None;
        }
        if plan.capped(active) {
            return None;
        }
        if matches!(
            &pending.event,
            Event::ConditionNamed { .. } | Event::Condition(_)
        ) {
            let value = match &pending.event {
                Event::ConditionNamed { value, .. } | Event::Condition(value) => *value,
                _ => false,
            };
            if self.slots[h.slot].runtime.matched != Some(value) {
                self.discard_pending_offer(h.slot, now, "condition_reverted");
                return None;
            }
        }
        let attempts = pending.attempts.saturating_add(1);
        if let Some(p) = self.slots[h.slot].runtime.pending_offer.as_mut() {
            p.attempts = attempts;
        }
        let mut lane = None;
        if config.target.kind == TargetKind::Llm {
            if let Some(a) = &mut self.admission {
                match a.choose(&self.slots, h, now, Attempt::Scheduled) {
                    Some(l) => lane = Some(l),
                    None => {
                        let reason = a
                            .last_refusal(h)
                            .map_or("admission_refused", |refusal| refusal.reason());
                        if let Some(p) = self.slots[h.slot].runtime.pending_offer.as_mut() {
                            p.last_reason = reason;
                        }
                        return None;
                    }
                }
            }
            if !admit_llm() {
                self.discard_pending_offer(h.slot, now, "host_unavailable");
                return None;
            }
        }
        let confirmation = plan.lifetime.grace;
        let Some(mut turn) = self.start(h, confirmation, now, pending.opportunity_us) else {
            self.discard_pending_offer(h.slot, now, "start_failed");
            return None;
        };
        {
            let s = &mut self.slots[h.slot];
            s.runtime.pending_offer = None;
            s.runtime.event_admitted = s.runtime.event_admitted.saturating_add(1);
            if config.source.kind == SourceKind::Condition {
                let cooldown_ms = config
                    .source
                    .condition
                    .as_ref()
                    .map_or(0, |c| c.cooldown_ms);
                s.runtime.cooldown_until = now.saturating_add(ms(cooldown_ms));
            }
            s.updated_at_us = now;
            s.fires = s.fires.saturating_add(1);
            s.last_fire_us = Some(now);
        }
        if let Some(payload) = &pending.payload {
            crate::signals::attach_payload(&mut turn, None, payload.clone());
        }
        if let (Some(a), Some(lane)) = (&mut self.admission, lane) {
            a.charge(lane, turn.sequence);
        }
        Some(turn)
    }

    /// Drop pending offers whose configured expiry or bounded pending deadline
    /// has arrived. The caller is the deterministic scheduler clock; this is
    /// not a polling timer and is invoked from ready/deliver wakes.
    pub fn settle_pending_events(&mut self, now: u64) {
        for slot in 0..self.slots.len() {
            let (deadline, expired) = {
                let s = &self.slots[slot];
                let Some(p) = &s.runtime.pending_offer else {
                    continue;
                };
                let expires = s.expiry_us();
                (p.deadline_us, expires.is_some_and(|e| now >= e))
            };
            if expired {
                self.discard_pending_offer(slot, now, "expired");
            } else if now > deadline {
                self.discard_pending_offer(slot, now, "pending_expired");
            }
        }
    }

    /// Drop the pending offer of one slot with a visible terminal receipt.
    /// This only accounts the event offer; CatchUp debt is settled explicitly
    /// by the terminal transitions (`end`, reincarnation and `Kernel::revoke`).
    pub(crate) fn discard_pending_offer(&mut self, slot: usize, now: u64, reason: &'static str) -> bool {
        let Some(s) = self.slots.get(slot) else {
            return false;
        };
        let h = Handle {
            kernel: self.id,
            slot,
            generation: s.generation,
        };
        drop_pending_slot(&mut self.slots[slot], h, now, reason, &mut self.event_notices)
    }

    /// Host scene/estop invalidation: drop every pending offer once with its
    /// own receipt; returns how many were dropped. No old event survives.
    pub fn discard_all_pending_events(&mut self, now: u64, reason: &'static str) -> usize {
        let mut dropped = 0;
        for slot in 0..self.slots.len() {
            if self.slots[slot].runtime.pending_offer.is_some()
                && self.discard_pending_offer(slot, now, reason)
            {
                dropped += 1;
            }
        }
        dropped
    }

    pub fn has_pending_event(&self, h: Handle) -> bool {
        self.lookup(h).is_some_and(|s| s.runtime.pending_offer.is_some())
    }

    pub fn pending_event_opportunity_us(&self, h: Handle) -> Option<u64> {
        self.lookup(h)?.runtime.pending_offer.as_ref().map(|p| p.opportunity_us)
    }

    pub fn pending_event_since_us(&self, h: Handle) -> Option<u64> {
        self.lookup(h)?.runtime.pending_offer.as_ref().map(|p| p.first_refused_us)
    }

    pub fn pending_event_deadline_us(&self, h: Handle) -> Option<u64> {
        self.lookup(h)?.runtime.pending_offer.as_ref().map(|p| p.deadline_us)
    }

    pub fn pending_event_startable(&self, h: Handle, now: u64) -> bool {
        let Some(s) = self.lookup(h) else { return false };
        let Some(plan) = s.dispatch else { return false };
        let Some(p) = s.runtime.pending_offer.as_ref() else { return false };
        s.state == State::Running
            && !halted(s)
            && !exhausted(s)
            && !single_round(s)
            && !plan.capped(s.active)
            && p.opportunity_us <= now
            && now <= p.deadline_us
            && plan.lifetime.expires_at_us.is_none_or(|e| now < e)
    }

    /// Earliest pending deadline for the next deterministic wake (or None).
    pub fn next_pending_event_deadline_us(&self) -> Option<u64> {
        self.slots
            .iter()
            .filter_map(|s| s.runtime.pending_offer.as_ref().map(|p| p.deadline_us))
            .min()
    }

    /// Observable event-opportunity ledger, separate from TickLedger.
    pub fn event_ledger(&self, h: Handle) -> Option<EventLedger> {
        let s = self.lookup(h)?;
        let rt = &s.runtime;
        let pending = rt.pending_offer.as_ref();
        Some(EventLedger {
            offered: rt.event_offered,
            admitted: rt.event_admitted,
            merged: rt.event_merged,
            dropped: rt.event_dropped,
            pending: u32::from(pending.is_some()),
            pending_since_us: pending.map(|p| p.first_refused_us),
            pending_superseded: pending.map_or(0, |p| p.superseded),
        })
    }

    /// Drain additive broadcast-event receipts. Host maps them to trigger.event.
    pub fn take_event_notices(&mut self) -> Vec<EventNotice> {
        self.event_notices.drain(..).collect()
    }
}

#[cfg(test)]
mod terminal_catch_up_debt_tests {
    use super::*;
    use crate::Decision;
    use crate::contract::TriggerConfig;
    use crate::contract::config::{
        Missed, ProgramRef, RenewMode, RpmClass, SourceKind, TargetKind,
    };
    use crate::entries::{Access, Entry};
    use crate::programs;

    fn catch_up_config(max_catch_up: u32, max_inflight: u32) -> TriggerConfig {
        let mut c = TriggerConfig::default();
        c.limits.expires_at_us = Some(3_600_000_000);
        c.source.kind = SourceKind::Periodic;
        c.source.first_ms = Some(0);
        c.source.period_ms = Some(1);
        c.schedule.missed = Missed::CatchUp;
        c.schedule.max_catch_up = Some(max_catch_up);
        c.schedule.max_inflight = Some(max_inflight);
        c.limits.budget.rpm_class = RpmClass::Reserved;
        c
    }

    fn register(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
        k.register_config(slot, crate::Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("registration")
    }

    fn program_catch_up_config() -> TriggerConfig {
        let mut c = catch_up_config(2, 1);
        c.target.kind = TargetKind::Program;
        c.target.program = Some(ProgramRef {
            id: 17,
            version: None,
            function: "predict".to_owned(),
        });
        c.limits.budget.rpm_class = RpmClass::Shared;
        c
    }

    fn install_program(k: &mut Kernel) {
        assert!(k.install_program(
            17,
            programs::Limits {
                concurrency: 4.try_into().unwrap(),
                pending_per_trigger: 8.try_into().unwrap(),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        ));
        assert!(
            k.export(
                17,
                "predict",
                Entry {
                    access: Access::Concurrent(2.try_into().unwrap()),
                    default: programs::Policy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .is_some()
        );
    }

    #[test]
    fn end_settles_in_memory_mismatch_once_and_ignores_repeat() {
        let mut k = Kernel::new(1);
        let h = register(&mut k, 0, catch_up_config(2, 1));
        let turn = k
            .trigger(h, Event::Timer, 3_000, || true)
            .expect("late tick");
        assert_eq!(k.slots[0].runtime.owed, 2);
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1);
        assert_eq!(k.slots[0].runtime.owed_due.len(), 2);
        k.tick_events.clear();
        // An in-memory count mismatch (restore rejects a non-empty owed_due
        // whose length differs from owed) is settled by max(owed, owed_due.len())
        // defensively and reports only the materialized due entries.
        k.slots[0].runtime.owed = 5;
        k.end(0, Status::Expired, 5_000, true);
        assert_eq!(k.slots[0].runtime.owed, 0);
        assert!(k.slots[0].runtime.owed_due.is_empty());
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1 + 5);
        let events = k.take_tick_events();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.outcome == "skipped"
            && e.reason == Some("expired")
            && e.at_us == 5_000
            && e.merged_into.is_none()));
        assert_eq!(
            events.iter().map(|e| e.opportunity_us).collect::<Vec<_>>(),
            vec![1_000, 2_000]
        );
        // A repeated end over the same Draining slot, even naming another
        // status, neither re-accounts nor emits a second receipt.
        k.end(0, Status::Expired, 6_000, true);
        k.end(0, Status::Revoked, 7_000, true);
        assert_eq!(k.slots[0].runtime.ticks_skipped, 6);
        assert_eq!(k.slots[0].runtime.owed, 0);
        assert!(k.take_tick_events().is_empty());
        assert_eq!(k.slots[0].terminal, Some(Status::Expired));
        k.fail(turn);
        assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    }

    #[test]
    fn terminal_end_without_debt_or_non_catch_up_does_not_account() {
        let mut k = Kernel::new(2);
        register(&mut k, 0, catch_up_config(2, 1));
        k.end(0, Status::Expired, 100, true);
        assert_eq!(
            (
                k.slots[0].runtime.owed,
                k.slots[0].runtime.ticks_skipped,
                k.slots[0].runtime.owed_due.len()
            ),
            (0, 0, 0)
        );
        assert!(k.take_tick_events().is_empty());

        let mut skip = catch_up_config(2, 1);
        skip.schedule.missed = Missed::Skip;
        skip.schedule.max_catch_up = None;
        let skipped = register(&mut k, 1, skip);
        let turn = k
            .trigger(skipped, Event::Timer, 3_000, || true)
            .expect("late tick");
        let before = k.slots[1].runtime.ticks_skipped;
        assert!(before > 0);
        k.tick_events.clear();
        k.end(1, Status::Expired, 4_000, true);
        assert_eq!(k.slots[1].runtime.ticks_skipped, before);
        assert!(k.take_tick_events().is_empty());
        k.fail(turn);
    }

    #[test]
    fn terminal_paths_settle_debt_once_with_their_reason() {
        // Kernel::revoke(FIRE) enters its explicit terminal branch.
        let mut k = Kernel::new(3);
        let h = register(&mut k, 0, catch_up_config(2, 1));
        let turn = k
            .trigger(h, Event::Timer, 3_000, || true)
            .expect("late tick");
        k.tick_events.clear();
        assert!(k.revoke(None, h, Rights::FIRE, |_, _, _| true));
        assert_eq!(k.slots[0].runtime.owed, 0);
        assert!(k.slots[0].runtime.owed_due.is_empty());
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1 + 2);
        let revoked = k.take_tick_events();
        assert_eq!(revoked.len(), 2);
        assert!(
            revoked
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("revoked") && e.at_us == 3_000)
        );
        k.fail(turn);
        assert_eq!(k.state(h).unwrap().status(), Status::Revoked);

        // A fire-only stop keeps the record but can never repay its debt.
        let s = register(&mut k, 1, catch_up_config(2, 1));
        let held = k
            .trigger(s, Event::Timer, 3_000, || true)
            .expect("late tick");
        k.tick_events.clear();
        assert!(k.stop_firing(s));
        assert_eq!(k.slots[1].runtime.owed, 0);
        assert_eq!(k.slots[1].runtime.ticks_skipped, 1 + 2);
        let stopped = k.take_tick_events();
        assert_eq!(stopped.len(), 2);
        assert!(
            stopped
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("stopped"))
        );
        k.fail(held);

        // A single-round lifecycle ends naturally when its round returns.
        let mut once = catch_up_config(2, 1);
        once.lifecycle.renew_mode = RenewMode::Once;
        let r = register(&mut k, 2, once);
        let only = k
            .trigger(r, Event::Timer, 3_000, || true)
            .expect("late tick");
        k.tick_events.clear();
        assert_eq!(k.finish(only, Decision::Renew), crate::Outcome::Stopped);
        assert_eq!(k.slots[2].runtime.owed, 0);
        assert_eq!(k.slots[2].runtime.ticks_skipped, 1 + 2);
        let natural = k.take_tick_events();
        assert_eq!(natural.len(), 2);
        assert!(
            natural
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("stopped"))
        );
    }

    #[test]
    fn revoke_terminal_settles_explicitly_and_non_terminal_keeps_debt() {
        let mut k = Kernel::new(2);
        install_program(&mut k);
        // VIEW and model-RUN-only revocations keep the generation live and
        // must leave its CatchUp debt untouched and emit no receipts.
        let h = register(&mut k, 0, catch_up_config(2, 1));
        let turn = k
            .trigger(h, Event::Timer, 3_000, || true)
            .expect("late tick");
        k.tick_events.clear();
        assert!(k.revoke(None, h, Rights::VIEW, |_, _, _| true));
        assert!(k.revoke(None, h, Rights::RUN, |_, _, _| true));
        assert_eq!(k.slots[0].runtime.owed, 2);
        assert_eq!(k.slots[0].runtime.owed_due.len(), 2);
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1);
        assert!(k.slots[0].terminal.is_none());
        assert!(k.take_tick_events().is_empty());
        // FIRE is terminal: settle exactly once at the revocation clock.
        assert!(k.revoke(None, h, Rights::FIRE, |_, _, _| true));
        assert_eq!(k.slots[0].runtime.owed, 0);
        assert!(k.slots[0].runtime.owed_due.is_empty());
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1 + 2);
        let revoked = k.take_tick_events();
        assert_eq!(revoked.len(), 2);
        assert!(
            revoked
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("revoked") && e.at_us == 3_000)
        );
        k.fail(turn);
        assert_eq!(k.state(h).unwrap().status(), Status::Revoked);
        assert!(k.take_tick_events().is_empty());

        // RUN revocation on a program target cancels the generation: that is
        // terminal too and uses the same explicit settlement.
        let p = register(&mut k, 1, program_catch_up_config());
        let held = k
            .trigger(p, Event::Timer, 3_000, || true)
            .expect("late tick");
        assert_eq!(k.slots[1].runtime.owed, 2);
        k.tick_events.clear();
        assert!(k.revoke(None, p, Rights::RUN, |_, _, _| true));
        assert_eq!(k.slots[1].runtime.owed, 0);
        assert!(k.slots[1].runtime.owed_due.is_empty());
        assert_eq!(k.slots[1].runtime.ticks_skipped, 1 + 2);
        let cancelled = k.take_tick_events();
        assert_eq!(cancelled.len(), 2);
        assert!(
            cancelled
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("revoked") && e.at_us == 3_000)
        );
        k.fail(held);
        assert_eq!(k.state(p).unwrap().status(), Status::Revoked);
    }

    #[test]
    fn install_config_missing_run_settles_terminal_debt() {
        let mut k = Kernel::new(1);
        install_program(&mut k);
        let h = register(&mut k, 0, catch_up_config(2, 1));
        let turn = k
            .trigger(h, Event::Timer, 3_000, || true)
            .expect("late tick");
        k.tick_events.clear();
        // Park a program replacement while the model generation still holds RUN.
        k.replace_config(
            h,
            Arc::new(program_catch_up_config()),
            crate::contract::ConfigVersion::new(2).unwrap(),
            3_100,
        )
        .expect("program replacement parks");
        // RUN revoked during drain is not terminal for a model generation, so
        // debt survives until the parked replacement actually installs.
        assert!(k.revoke(None, h, Rights::RUN, |_, _, _| true));
        assert_eq!(k.slots[0].runtime.owed, 2);
        assert_eq!(k.slots[0].runtime.owed_due.len(), 2);
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1);
        assert!(k.take_tick_events().is_empty());
        // Draining installs the parked program without RUN: missing_run ends
        // the generation and settles the debt once.
        k.finish(turn, Decision::Renew);
        assert_eq!(k.slots[0].runtime.owed, 0);
        assert!(k.slots[0].runtime.owed_due.is_empty());
        assert_eq!(k.slots[0].runtime.ticks_skipped, 1 + 2);
        assert_eq!(k.slots[0].terminal, Some(Status::Revoked));
        let settled = k.take_tick_events();
        assert_eq!(settled.len(), 2);
        assert!(
            settled
                .iter()
                .all(|e| e.outcome == "skipped" && e.reason == Some("revoked"))
        );
        assert_eq!(k.state(h).unwrap().status(), Status::Revoked);
    }
}
