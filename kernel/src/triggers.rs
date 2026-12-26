//! Host-driven monotonic microsecond clock. No sleeping or program execution on the kernel thread.
//!
//! Two kinds of instance share the slot table. A legacy instance keeps its
//! `ScheduleState`; a contract-configured instance keeps an `Arc<TriggerConfig>`
//! plus [`ConfigRuntime`] and is scheduled by the rules of
//! `docs/ARCHITECTURE.md` section 5.
use crate::{
    Handle, Kernel, Rights, Slot, State, Turn,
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

/// Where a signal goes and what it carries.
#[derive(Clone, Copy)]
pub(crate) struct Delivery<'a> {
    /// The name a named signal is sent to; `None` for the handle-addressed form.
    pub(crate) named: Option<&'a str>,
    /// The payload the receiving rounds read.
    pub(crate) payload: Option<&'a Value>,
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
fn arm(config: &TriggerConfig, now: u64, runtime: &mut ConfigRuntime) {
    let last = runtime.last;
    *runtime = ConfigRuntime {
        base: first_slot(config, now),
        last,
        ..Default::default()
    };
}

/// Next timer deadline including jitter.
pub(crate) fn due_of(index: usize, slot: &Slot, config: &TriggerConfig) -> u64 {
    tick_due(index, slot.generation, config, slot.runtime.base, slot.runtime.tick)
}

/// Due instant of the timer tick numbered `tick` from `base`.
fn tick_due(index: usize, generation: u64, config: &TriggerConfig, base: u64, tick: u64) -> u64 {
    match config.source.kind {
        SourceKind::Periodic => base.saturating_add(jitter_us(
            index,
            generation,
            tick,
            ms(config.source.jitter_ms.unwrap_or(0)),
        )),
        _ => base,
    }
}

/// Due instant of a later tick `offset` periods after `base`/`tick`.
fn due_after(index: usize, generation: u64, config: &TriggerConfig, base: u64, tick: u64, offset: u64) -> u64 {
    let period = ms(config.source.period_ms.unwrap_or(1));
    tick_due(
        index,
        generation,
        config,
        base.saturating_add(period.saturating_mul(offset)),
        tick.saturating_add(offset),
    )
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
    now: u64,
    events: &mut VecDeque<TickEvent>,
) {
    let period = ms(config.source.period_ms.unwrap_or(1));
    let base = slot.runtime.base;
    let tick = slot.runtime.tick;
    let missed = (now.saturating_sub(base)) / period + 1;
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
            for k in 1..missed.min(129) {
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
            for k in 1..missed.min(129) {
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
            let cap = extra
                .min(u64::from(config.schedule.max_catch_up.unwrap_or(1)))
                .min(left) as u32;
            for k in 1..=u64::from(cap) {
                let due = due_after(index, generation, config, base, tick, k);
                rt.owed_due.push_back(due);
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due,
                    outcome: "owed",
                    reason: None,
                    merged_into: None,
                });
            }
            rt.owed = rt.owed_due.len() as u32;
            let dropped = extra.saturating_sub(u64::from(cap));
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(dropped);
            for k in (1 + u64::from(cap))..missed.min(129) {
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
    now: u64,
    reason: &'static str,
    events: &mut VecDeque<TickEvent>,
) {
    let period = ms(config.source.period_ms.unwrap_or(1));
    let base = slot.runtime.base;
    let tick = slot.runtime.tick;
    let missed = (now.saturating_sub(base)) / period + 1;
    let left = config
        .limits
        .max_fires
        .map_or(u64::from(u32::MAX), |n| u64::from(n).saturating_sub(slot.fires));
    let rt = &mut slot.runtime;
    rt.opportunities = rt.opportunities.saturating_add(missed.saturating_sub(1));
    match config.schedule.missed {
        Missed::Skip => {
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(missed);
            for k in 0..missed.min(128) {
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
            let latest = due_after(index, generation, config, base, tick, missed - 1);
            let overwritten = missed.saturating_sub(1) + u64::from(rt.trailing_due.is_some());
            rt.ticks_coalesced = rt.ticks_coalesced.saturating_add(overwritten);
            if let Some(previous) = rt.trailing_due {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: previous,
                    outcome: "coalesced",
                    reason: Some(reason),
                    merged_into: Some(latest),
                });
            }
            for k in 0..(missed - 1).min(128) {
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
            let room = u64::from(config.schedule.max_catch_up.unwrap_or(1))
                .min(left)
                .saturating_sub(rt.owed_due.len() as u64);
            let cap = missed.min(room);
            for k in 0..cap {
                let due = due_after(index, generation, config, base, tick, k);
                rt.owed_due.push_back(due);
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due,
                    outcome: "owed",
                    reason: None,
                    merged_into: None,
                });
            }
            rt.owed = rt.owed_due.len() as u32;
            let dropped = missed.saturating_sub(cap);
            rt.ticks_skipped = rt.ticks_skipped.saturating_add(dropped);
            for k in cap..missed.min(cap.saturating_add(128)) {
                events.push_back(TickEvent {
                    trigger: h,
                    at_us: now,
                    opportunity_us: due_after(index, generation, config, base, tick, k),
                    outcome: "skipped",
                    reason: Some("catch_up_limit"),
                    merged_into: None,
                });
            }
            rt.pending_due = None;
        }
    }
    rt.base = base.saturating_add(missed.saturating_mul(period));
    rt.tick = tick.saturating_add(missed);
    if config.schedule.missed == Missed::Coalesce {
        rt.base = now.saturating_add(period);
    }
}

/// No new round starts while this holds: paused, staged, or draining towards a
/// replacement configuration.
fn halted(slot: &Slot) -> bool {
    slot.paused
        || slot.awaiting.is_some()
        || slot.pending.is_some()
        || slot.config.as_ref().is_some_and(|c| !c.lifecycle.enabled)
}

/// The instance has no round left to start.
pub(super) fn exhausted(slot: &Slot) -> bool {
    slot.runtime.spent
        || slot
            .config
            .as_ref()
            .is_some_and(|c| c.limits.max_fires.is_some_and(|n| slot.fires >= u64::from(n)))
}

/// `lifecycle.renew_mode = once`: the instance ends after the round it started.
fn single_round(slot: &Slot) -> bool {
    slot.fires >= 1
        && slot
            .config
            .as_ref()
            .is_some_and(|c| c.lifecycle.renew_mode == RenewMode::Once)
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
    let old: BTreeMap<String, (FieldPath, Value)> = leaves_of(&before.to_value())
        .into_iter()
        .map(|(path, value)| (path.to_string(), (path, value)))
        .collect();
    let mut changes = Vec::new();
    let mut kept = Vec::new();
    for (path, value) in leaves_of(&after.to_value()) {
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
        let h = self.adopt_instance(index, ring, rights, config, now)?;
        let config = self.slots[index]
            .config
            .clone()
            .expect("the instance was just bound");
        self.events.push_back(ConfigEvent::created(&Snapshot {
            version: ConfigVersion::FIRST,
            at_us: now,
            by: Actor::Host,
            config,
        }));
        Ok(h)
    }

    /// Everything `register_config` does except reporting the creation: the
    /// caller already produced that event.
    pub(crate) fn adopt_instance(
        &mut self,
        index: usize,
        ring: crate::Ring,
        rights: Rights,
        config: Arc<TriggerConfig>,
        now: u64,
    ) -> Result<Handle, RegisterError> {
        self.can_adopt(index, rights, &config, now, None)?;
        Ok(self.install_instance(index, ring, rights, config, now))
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
        if let Some(reason) = self.budget_refusal(config, replacing_handle, now) {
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
        let h = self.register(index, rights).expect("the slot was checked");
        let config = normalized(&config, crate::harness::id(h), ring);
        let s = &mut self.slots[index];
        s.ring = ring;
        if config.target.kind != TargetKind::Llm {
            s.cancellation = Some(Default::default());
        }
        s.version = ConfigVersion::FIRST;
        s.created_at_us = now;
        s.updated_at_us = now;
        arm(&config, now, &mut s.runtime);
        s.config = Some(config.clone());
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
        if s.config.is_none() || s.terminal.is_some() || s.state == State::Draining {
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
                        State::PendingGrace if s.paused => Status::Paused,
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
    pub fn replace_config(
        &mut self,
        h: Handle,
        next: Arc<TriggerConfig>,
        version: ConfigVersion,
        now: u64,
    ) -> Result<(), ReplaceError> {
        let (next, plan) = self.check_replacement(h, &next, version, now)?;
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
        let rights = s.rights;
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
        let mut drain = false;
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
        // A replacement that turns the instance into a program entry needs
        // RUN. A model instance never held it, so a switch from a model to a
        // program grants the executable right the new target requires; every
        // other bit is still the slot's own, with its revocations intact.
        let mut target_rights = rights;
        if next.target.kind != TargetKind::Llm {
            if s.run_revoked && !rights.contains(Rights::RUN) {
                return Err(ReplaceError::Target(TargetError::Rights));
            }
            target_rights = target_rights | Rights::RUN;
        }
        self.check_target(&next, target_rights).map_err(ReplaceError::Target)?;
        // Voice binding and the temporary raise are host-side effects of these
        // budget fields. A replacement that asks for something the configured
        // admission cannot grant is refused before it is parked or committed.
        if let Some(reason) = self.budget_refusal(&next, Some(h), now) {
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
        let s = &mut self.slots[h.slot];
        s.updated_at_us = now;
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

    /// Put events a caller produced into the kernel queue.
    pub(crate) fn push_events(&mut self, events: impl IntoIterator<Item = ConfigEvent>) {
        self.events.extend(events);
    }

    /// Take every event that is due, in order. Terminal events are produced
    /// here, so a caller sees them after any call that ended an instance.
    pub fn drain_events(&mut self) -> Vec<ConfigEvent> {
        self.settle();
        self.events.drain(..).collect()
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
            self.events.push_back(event);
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
        self.expire(now);
        let mut due: Vec<(u8, u64, usize)> = Vec::new();
        for (slot, s) in self.slots.iter().enumerate() {
            if s.state == State::Vacant || s.config.is_none() {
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
            let priority = s.config.as_ref().map_or(0, |c| c.schedule.priority);
            if s.stopped {
                continue;
            }
            if s.state == State::PendingGrace || s.runtime.owed > 0 {
                due.push((priority, now, slot));
            } else if let Some(at) = self.next_due_us(h)
                && at <= now
            {
                due.push((priority, at, slot));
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
            let event = if s.state == State::PendingGrace {
                Event::Grace
            } else {
                Event::Timer
            };
            // One trigger attempt per slot per pass: a catch-up debt or a
            // coalesced trailing tick never drains a whole backlog into one
            // release and can never eat every fresh slot in the same pass.
            if let Some(t) = self.trigger(h, event.clone(), now, || admit(h)) {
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
        let targets = match &event {
            Event::ConditionNamed { name, .. } => self.subscribers(SourceKind::Condition, |s| matches_name(s, name)),
            Event::Condition(_) => self.subscribers(SourceKind::Condition, matches_unnamed),
            Event::Signal { name } => self.signal_subscribers(name),
            Event::ExternalChannel { channel } => self.subscribers(SourceKind::External, |s| matches_name(s, channel)),
            Event::External => self.subscribers(SourceKind::External, matches_unnamed),
            // FrameChange is a local watcher decision, not a broadcast address:
            // numeric feed ids live in each Trigger's own capture.feeds namespace.
            // Only the Host's directed deliver_frame_change_to(target, ...) may
            // start the actual emitter's round.
            Event::FrameChange { .. } => Vec::new(),
            Event::Timer | Event::Grace => Vec::new(),
        };
        let turns = targets
            .into_iter()
            .filter_map(|h| self.trigger(h, event.clone(), now, || admit(h)))
            .map(|mut turn| {
                if let Some(payload) = &payload {
                    crate::signals::attach_payload(&mut turn, None, payload.clone());
                }
                turn
            })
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
                    Delivery {
                        named: Some(name),
                        payload: payload.as_ref(),
                    },
                    &allow,
                    &mut admit,
                )
            })
            .collect();
        Ok(turns)
    }

    /// Due time is an absolute timestamp. A late host skips missed slots.
    pub fn next_due_us(&self, h: Handle) -> Option<u64> {
        let slot = self.lookup(h)?;
        if slot.stopped {
            return None;
        }
        if let Some(config) = &slot.config {
            if !matches!(config.source.kind, SourceKind::Once | SourceKind::Periodic) {
                return None;
            }
            // Pending catch-up debt or a coalesced trailing tick is the next
            // opportunity the scheduler must serve, even while the nominal
            // base has already moved past it.
            let due = slot
                .runtime
                .owed_due
                .front()
                .copied()
                .or(slot.runtime.trailing_due)
                .unwrap_or_else(|| due_of(h.slot, slot, config));
            return (!halted(slot)
                && slot.state == State::Running
                && !exhausted(slot)
                && !single_round(slot)
                && !config.limits.expires_at_us.is_some_and(|e| due >= e))
            .then_some(due);
        }
        let p = slot.schedule?;
        (!slot.paused
            && slot.awaiting.is_none()
            && slot.state == State::Running
            && p.remaining > 0
            && p.due < p.config.expires_us
            && matches!(
                p.config.source,
                Source::Once { .. } | Source::Periodic { .. }
            ))
        .then_some(p.due)
    }

    /// Accounted periodic opportunities of one contract-configured instance.
    pub fn tick_ledger(&self, h: Handle) -> Option<TickLedger> {
        let s = self.lookup(h)?;
        let rt = &s.runtime;
        Some(TickLedger {
            opportunities: rt.opportunities,
            fires: s.fires,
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
        for slot in 0..self.slots.len() {
            let s = &self.slots[slot];
            if s.state == State::Vacant {
                continue;
            }
            let expired = match (&s.config, &s.schedule) {
                (Some(c), _) => c.limits.expires_at_us.is_some_and(|e| now >= e),
                (None, Some(p)) => now >= p.config.expires_us,
                (None, None) => false,
            };
            if expired {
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
            return self.fire_config(h, event, now, 0, admit_llm);
        }
        self.fire(h, Some(event), now, 0, admit_llm)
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
    pub(crate) fn signal_checked(
        &mut self,
        caller: &Turn,
        to: Handle,
        now: u64,
        allow: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        if caller.executor_only() {
            return None;
        }
        self.deliver_signal(caller, to, now, allow, admit_llm)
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
            Delivery {
                named: None,
                payload: None,
            },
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
            Delivery {
                named: None,
                payload,
            },
            allow,
            admit_llm,
        )
    }

    /// One authorized signal delivery. `named` is `None` for the
    /// handle-addressed form, which reaches a contract instance only when its
    /// signal name is `*` or empty. A named signal reaches the instances
    /// subscribed to that name.
    fn deliver_checked(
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
        let s = self.lookup(to)?;
        let event = match (&s.config, &s.schedule) {
            (Some(c), _) => {
                let spec = c.source.signal.as_ref()?;
                if c.source.kind != SourceKind::Signal {
                    return None;
                }
                // A named broadcast never reaches a call-only endpoint: it is
                // excluded while matching, before anything is charged.
                if delivery.named.is_some() && c.source.is_call_only() {
                    return None;
                }
                match delivery.named {
                    Some(name) if matches_name(&spec.name, name) => Event::Signal {
                        name: name.to_string(),
                    },
                    // The handle-addressed form reaches a contract instance
                    // only when its signal name is `*` or empty.
                    None if matches_unnamed(&spec.name) => Event::Signal {
                        name: "*".to_string(),
                    },
                    _ => return None,
                }
            }
            (None, Some(p)) if delivery.named.is_none() && p.config.source == Source::Signal => {
                Event::Timer
            }
            _ => return None,
        };
        if !allow(caller.source, to) {
            return None;
        }
        let target = self.target(to)?;
        let token = if target.named() {
            let slot = self.lookup(caller.source)?;
            if let Target::Kernel(b) = target
                && !slot.rights.contains(b.rights())
            {
                return None;
            }
            Some(slot.grants.iter().find(|(t, _)| *t == target)?.1.clone())
        } else {
            None
        };
        let mut child = match s.config.is_some() {
            true => self.fire_config(to, event, now, caller.depth + 1, admit)?,
            false => self.fire(to, None, now, caller.depth + 1, admit)?,
        };
        child.grant = token;
        // The kernel records who woke the round; the payload cannot name it.
        child.carried = std::sync::Arc::new(crate::Carried {
            inference: child.carried.inference,
            config: child.carried.config.clone(),
            caller: Some(caller.source),
        });
        if let Some(payload) = delivery.payload {
            crate::signals::attach_payload(&mut child, Some(caller.source), payload.clone());
        }
        Some(child)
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
                    p.due = now.saturating_add(period - (now - p.due) % period);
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
            let periodic = !grace && matches!(p.config.source, Source::Periodic { .. });
            if let Some(a) = &mut self.admission {
                lane = Some(a.choose(&self.slots, h, now, periodic)?);
            }
            if !admit() {
                return None;
            }
        }
        let p = self.slots[h.slot].schedule.as_mut()?;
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
        match config.target.kind {
            TargetKind::Llm => Some(Target::Llm),
            TargetKind::Program => {
                let p = config.target.program.as_ref()?;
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
            TargetKind::Macro => {
                let m = config.target.r#macro.as_ref()?;
                Some(Target::Macro { id: m.id, version: m.version })
            }
        }
    }

    /// Whether the instance is past its expiry at `now`. A slot that is
    /// neither legacy nor contract-configured counts as expired.
    pub(crate) fn expired_at(&self, h: Handle, now: u64) -> bool {
        match self.lookup(h) {
            Some(s) => match (&s.config, &s.schedule) {
                (Some(c), _) => c.limits.expires_at_us.is_some_and(|e| now >= e),
                (None, Some(p)) => now >= p.config.expires_us,
                (None, None) => true,
            },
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

    /// Live contract instances of one source kind whose subscribed name passes
    /// the test, in `schedule.priority` order.
    fn subscribers(&self, kind: SourceKind, subscribed: impl Fn(&str) -> bool) -> Vec<Handle> {
        let mut rows: Vec<(u8, usize, u64)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, s)| {
                let c = s.config.as_ref()?;
                if s.state == State::Vacant || c.source.kind != kind {
                    return None;
                }
                let name = match kind {
                    SourceKind::Condition => c.source.condition.as_ref()?.r#ref.as_str(),
                    SourceKind::Signal => c.source.signal.as_ref()?.name.as_str(),
                    SourceKind::External => c.source.external.as_ref()?.channel.as_str(),
                    SourceKind::FrameChange => return None,
                    _ => return None,
                };
                subscribed(name).then(|| (c.schedule.priority, slot, s.generation))
            })
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        rows.into_iter()
            .map(|(_, slot, generation)| Handle {
                kernel: self.id,
                slot,
                generation,
            })
            .collect()
    }

    /// The contract instances a named signal reaches: the subscribers of the
    /// name, without the endpoints that take handle-addressed calls only.
    fn signal_subscribers(&self, name: &str) -> Vec<Handle> {
        self.subscribers(SourceKind::Signal, |s| matches_name(s, name))
            .into_iter()
            .filter(|h| {
                !self
                    .lookup(*h)
                    .is_some_and(|s| s.config.as_ref().is_some_and(|c| c.source.is_call_only()))
            })
            .collect()
    }

    /// Take an instance out of service and record why.
    pub(crate) fn end(&mut self, slot: usize, status: Status, at: u64, cancel: bool) {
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
        let s = &mut self.slots[slot];
        if before.source != next.source {
            arm(&next, now, &mut s.runtime);
        }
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
        s.config = Some(next);
        s.version = version;
        s.updated_at_us = now;
        if emit {
            self.events.push_back(event);
        }
        if missing_run {
            // A model slot whose parked program replacement needs RUN cannot
            // execute it after RUN was revoked during the drain. End the
            // generation instead of letting the old target restart or handing
            // the revoked right back to the new one.
            let s = &mut self.slots[slot];
            s.mark(Status::Revoked);
            s.stop();
        }
        self.rebind(slot);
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
        let spent = exhausted(s);
        let single = single_round(s);
        if s.latest_decision >= turn.sequence
            || (turn.grace && s.state != State::InGrace)
            || (!turn.grace && s.state != State::Running)
        {
            if s.active == 0 && s.state == State::Running && (spent || single) {
                if spent {
                    self.end(slot, Status::Exhausted, self.clock, false);
                } else {
                    self.slots[slot].stop();
                }
            }
            return Outcome::Stale;
        }
        // No round is left to start: the instance ends when its last round
        // returns. `renew_mode = once` ends without a terminal status.
        if spent || single {
            if s.active > 0 {
                return Outcome::Stale;
            }
            if spent {
                self.end(slot, Status::Exhausted, self.clock, false);
            } else {
                self.slots[slot].stop();
            }
            return Outcome::Stopped;
        }
        if decision.is_none() && !turn.grace {
            return Outcome::Continued;
        }
        let s = &mut self.slots[slot];
        s.latest_decision = turn.sequence;
        let auto = s
            .config
            .as_ref()
            .is_some_and(|c| c.lifecycle.renew_mode == RenewMode::Auto);
        let change_driven = s
            .config
            .as_ref()
            .is_some_and(|c| c.source.kind == SourceKind::FrameChange);
        match decision {
            Some(Decision::Renew) if s.rights.contains(Rights::RENEW) => {
                s.state = State::Running;
                Outcome::Continued
            }
            // A normal completion of an auto-renewing instance keeps it running.
            // A frame_change round is already a complete, change-driven
            // observation: its silent model completion must not schedule an
            // automatic Grace confirmation for the same frame/epoch (that would
            // charge one settled change twice without a new change or anchor).
            // It stays Running and waits for the next ChangeDecision::Emit.
            Some(Decision::Silent) if !turn.grace && (auto || change_driven) => {
                s.state = State::Running;
                Outcome::Continued
            }
            Some(Decision::Silent) if !turn.grace => {
                s.state = State::PendingGrace;
                Outcome::ScheduleGrace
            }
            // Renewal was asked for without the right to renew.
            Some(Decision::Renew) => {
                self.end(slot, Status::Revoked, self.clock, false);
                Outcome::Stopped
            }
            _ => {
                s.stop();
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
    ) -> Option<Turn> {
        let config = self.lookup(h).filter(|s| !s.stopped)?.config.clone()?;
        self.clock = self.clock.max(now);
        if config.limits.expires_at_us.is_some_and(|e| now >= e) {
            self.end(h.slot, Status::Expired, now, true);
            return None;
        }
        if self.target_of(&config).is_none() {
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
        let s = &mut self.slots[h.slot];
        if now < s.runtime.last {
            return None;
        }
        s.runtime.last = now;
        if halted(s) {
            return None;
        }
        // Two different confirmations share the `Turn::is_grace` marking. The
        // one-shot `Event::Grace` after silence is free; a source event on a
        // `config.lifecycle.grace` confirmation instance is a charged round.
        let silent_grace = event == Event::Grace;
        let confirmation = silent_grace || config.lifecycle.grace;
        let charged = !silent_grace;
        // Reaching the in-flight ceiling stops emission unless the Trigger's
        // selected missed policy accounts for the tick. A follow=true model
        // Trigger additionally waits for its one leader: a second same-base
        // sibling would only be stale-aborted at commit.
        let capped = s.active as u32 >= config.effective_max_inflight();
        let follows = config.target.kind == TargetKind::Llm && config.context.follow;
        let follow_blocked = follows && s.active > 0;
        let mut opportunity_us = now;
        let mut periodic_fresh = false;
        let mut periodic_owed = false;
        let mut periodic_trailing = false;
        let mut cooldown = None;
        if silent_grace {
            if s.state != State::PendingGrace || exhausted(s) || capped {
                return None;
            }
        } else {
            if s.state != State::Running || exhausted(s) || single_round(s) {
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
                            advance_periodic_blocked(index, generation, h, s, &config, now, reason, &mut self.tick_events);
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
                    if !edge || now < s.runtime.cooldown_until || capped {
                        return None;
                    }
                    cooldown = Some(now.saturating_add(ms(spec.cooldown_ms)));
                }
                SourceKind::Signal => {
                    let Event::Signal { name } = &event else {
                        return None;
                    };
                    if !matches_name(&config.source.signal.as_ref()?.name, name) || capped {
                        return None;
                    }
                }
                SourceKind::External => {
                    let channel = match &event {
                        Event::ExternalChannel { channel } => {
                            matches_name(&config.source.external.as_ref()?.channel, channel)
                        }
                        Event::External => matches_unnamed(&config.source.external.as_ref()?.channel),
                        _ => return None,
                    };
                    if !channel || capped {
                        return None;
                    }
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
        let mut lane = None;
        if config.target.kind == TargetKind::Llm {
            let timer = charged && config.source.kind == SourceKind::Periodic;
            if let Some(a) = &mut self.admission {
                match a.choose(&self.slots, h, now, timer) {
                    Some(l) => lane = Some(l),
                    None => {
                        // Global admission refused: the opportunity stays
                        // pending and due; the host retries at refund.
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
                        now,
                        "host_unavailable",
                        &mut self.tick_events,
                    );
                }
                return None;
            }
        }
        // The round is admitted: commit what the source consumed.
        let s = &mut self.slots[h.slot];
        s.updated_at_us = now;
        if charged {
            if let Some(until) = cooldown {
                s.runtime.cooldown_until = until;
            }
            if config.source.kind == SourceKind::Periodic {
                if periodic_fresh {
                    if let Some(due) = s.runtime.pending_due.take() {
                        opportunity_us = due;
                    }
                    let index = h.slot;
                    let generation = s.generation;
                    advance_periodic_after_fire(index, generation, h, s, &config, now, &mut self.tick_events);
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
        let mut t = self.start(h, confirmation, now, opportunity_us)?;
        if let (Some(a), Some(lane)) = (&mut self.admission, lane) {
            a.charge(lane, t.sequence);
        }
        t.depth = depth;
        Some(t)
    }
}
