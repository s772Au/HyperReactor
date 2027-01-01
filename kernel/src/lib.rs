//! Single writer. The host owns time, admission, policy and effect execution.
pub mod admission;
pub mod adapter;
pub mod budget;
pub mod change;
pub mod checkpoint;
#[cfg(feature = "browser-host")]
pub mod browser;
pub mod content_class;
pub mod contract;
pub mod entries;
pub mod field_acl;
pub mod executor;
pub mod frames;
pub mod harness;
#[cfg(feature = "sqlite")]
pub mod history;
pub mod host;
pub mod inference;
pub mod input;
pub mod macros;
pub mod media;
pub mod native;
pub mod obs;
/// Explicitly enabled, host-local AnyMatching operator control plane.
pub mod operator;
pub mod pool;
pub mod programs;
pub mod prompt;
pub mod request_cache;
pub mod roi;
pub mod security;
pub mod signals;
#[cfg(feature = "sqlite")]
pub mod sql_source;
pub mod stream_drain;
pub mod testing;
pub mod timing;
pub mod transport;
pub mod tools;
pub mod triggers;
pub mod voice;
pub mod wait;
pub mod archive_host;
use std::sync::atomic::{AtomicU64, Ordering};
use contract::{Actor, ConfigEvent, ConfigVersion, Status, TriggerConfig};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use triggers::{ConfigRuntime, ScheduleState, Target};

/// Management ceiling, independent of model effort, latency and routing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Ring {
    System,
    Supervisor,
    #[default]
    Reactor,
}
impl Ring {
    fn may_manage(self, target: Self) -> bool {
        match self {
            Self::System => true,
            Self::Supervisor => target != Self::System,
            Self::Reactor => target == Self::Reactor,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Handle {
    kernel: u64,
    slot: usize,
    generation: u64,
}
impl Handle {
    /// Zero-based slot index of this generation.
    pub fn slot(&self) -> usize {
        self.slot
    }
}

#[derive(Debug)]
#[must_use = "return each issued turn to finish or fail"]
pub struct Turn {
    fired_us: u64,
    /// The scheduled opportunity this round serves (Periodic due tick, or the
    /// event arrival instant). Validity is measured from here, never from the
    /// later admission/firing instant.
    opportunity_us: u64,
    /// Oldest observation timestamp actually used to assemble this round.
    evidence_us: Option<u64>,
    /// Earliest hard age deadline of any observation actually used by the round.
    evidence_deadline_us: Option<u64>,
    /// Earliest scene generation of a frame that authorized this round's
    /// evidence. A round that ever held old-scene pixels stays bound to that
    /// generation even after a later fresh read in the current scene.
    evidence_generation: Option<u64>,
    recipe: Option<std::sync::Arc<prompt::Recipe>>,
    renew_requested: bool,
    collected: bool,
    staged: bool,
    macro_sent: bool,
    source: Handle,
    ring: Ring,
    sequence: u64,
    grace: bool,
    target: Target,
    depth: u8,
    grant: Option<programs::Cancellation>,
    signal: Option<Box<signals::Message>>,
    cancellation: Option<programs::Cancellation>,
    /// What the round carries from the instance that emitted it.
    carried: Arc<Carried>,
}

/// The inference profile and, for a contract-configured instance, the
/// configuration snapshot a round was emitted with, plus the caller the kernel
/// recorded when a round was woken by `call` or `signal`. An in-flight round
/// only ever reads its own snapshot. They share one pointer so that `Turn`
/// stays below the size at which every `Result<Stream, Turn>` signature is
/// flagged.
#[derive(Debug)]
pub(crate) struct Carried {
    pub(crate) inference: inference::Profile,
    pub(crate) config: Option<Arc<TriggerConfig>>,
    /// The source of the round that woke this one, as the kernel recorded it.
    pub(crate) caller: Option<Handle>,
}
impl Carried {
    /// Whether this still describes the slot it was built from.
    fn current(&self, inference: inference::Profile, config: Option<&Arc<TriggerConfig>>) -> bool {
        self.inference == inference
            && match (&self.config, config) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}
impl Turn {
    /// Monotonic emission time of this turn.
    pub fn fired_us(&self) -> u64 {
        self.fired_us
    }
    pub fn opportunity_us(&self) -> u64 {
        self.opportunity_us
    }
    pub(crate) fn evidence_us(&self) -> Option<u64> {
        self.evidence_us
    }
    pub(crate) fn evidence_deadline_us(&self) -> Option<u64> {
        self.evidence_deadline_us
    }
    pub(crate) fn evidence_generation(&self) -> Option<u64> {
        self.evidence_generation
    }
    /// Whether this invocation has used frame evidence (pixels, a pin, a
    /// delegated frame or managed auto-input). Such evidence taints every
    /// outbound side effect of the Program invocation, not only Frame requests.
    pub(crate) fn has_frame_evidence(&self) -> bool {
        self.evidence_us.is_some()
            || self.evidence_deadline_us.is_some()
            || self.evidence_generation.is_some()
    }
    /// Bind frame evidence to the scene generation in which it was issued.
    /// Callers keep the earliest generation: a later fresh read never
    /// re-arms a capability issued for an older scene.
    pub(crate) fn set_evidence_generation(&mut self, generation: Option<u64>) {
        self.evidence_generation = generation;
    }
    /// The absolute hard gate for actions and frame delegation, matching
    /// `RoundState::action_deadline_us`: the earlier of the evidence deadline
    /// and validity anchored at min(opportunity, oldest evidence). A child
    /// inheriting evidence receives this absolute deadline so it cannot
    /// outlive the caller's validity window.
    pub(crate) fn action_deadline_us(&self) -> Option<u64> {
        let anchor = self
            .evidence_us
            .map_or(self.opportunity_us, |evidence| evidence.min(self.opportunity_us));
        let validity = self
            .config()
            .and_then(|config| config.validity.max_age_ms)
            .map(|ms| anchor.saturating_add(ms.saturating_mul(1_000)));
        match (validity, self.evidence_deadline_us) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    /// The host records the oldest used observation and its hard deadline
    /// after assembly, before opening the kernel stream.
    pub fn set_evidence(&mut self, oldest_us: Option<u64>, deadline_us: Option<u64>) {
        self.evidence_us = oldest_us;
        self.evidence_deadline_us = deadline_us;
    }
    pub fn is_grace(&self) -> bool {
        self.grace
    }
    pub fn ring(&self) -> Ring {
        self.ring
    }
    pub fn target(&self) -> Target {
        self.target
    }
    pub fn profile(&self) -> inference::Profile {
        self.carried.inference
    }
    pub fn source(&self) -> Handle {
        self.source
    }
    /// The configuration this round was emitted with. `None` for legacy slots.
    pub fn config(&self) -> Option<&Arc<TriggerConfig>> {
        self.carried.config.as_ref()
    }
    /// The round that woke this one with `call` or `signal`, as the kernel
    /// recorded it when it delivered. `None` for a round started by a timer,
    /// a condition or an external channel. The identity never comes from the
    /// payload, and the caller holds no right on this instance because of it.
    pub fn caller(&self) -> Option<Handle> {
        self.carried.caller
    }
    /// A second handle to the same round: same sequence, source, Ring, target,
    /// depth, tokens and snapshot, with the flags as they are right now. It
    /// carries no signal payload, so it is not the turn of a `call`.
    ///
    /// The kernel keeps one in a stream whose turn was taken, so that the
    /// round goes on reading its own state. A host that may lose the turn it
    /// took can keep a twin and give that back instead.
    pub fn twin(&self) -> Turn {
        Turn {
            fired_us: self.fired_us,
            opportunity_us: self.opportunity_us,
            evidence_us: self.evidence_us,
            evidence_deadline_us: self.evidence_deadline_us,
            evidence_generation: self.evidence_generation,
            recipe: self.recipe.clone(),
            renew_requested: self.renew_requested,
            collected: self.collected,
            staged: self.staged,
            macro_sent: self.macro_sent,
            source: self.source,
            ring: self.ring,
            sequence: self.sequence,
            grace: self.grace,
            target: self.target,
            depth: self.depth,
            grant: self.grant.clone(),
            signal: None,
            cancellation: self.cancellation.clone(),
            carried: self.carried.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rights(u32);
impl Rights {
    pub const FIRE: Self = Self(1);
    pub const HID: Self = Self(1 << 1);
    pub const TTS: Self = Self(1 << 2);
    pub const HUD: Self = Self(1 << 3);
    pub const VIRTUAL: Self = Self(1 << 4);
    pub const COMMIT: Self = Self(1 << 5);
    pub const REVOKE: Self = Self(1 << 6);
    pub const RENEW: Self = Self(1 << 7);
    pub const CONDITION: Self = Self(1 << 8);
    pub const MESSAGE: Self = Self(1 << 9);
    pub const FREQUENCY: Self = Self(1 << 10);
    pub const CAPTURE: Self = Self(1 << 11);
    pub const VIEW: Self = Self(1 << 12);
    pub const INFERENCE: Self = Self(1 << 13);
    pub const SIGNAL: Self = Self(1 << 14);
    pub const RUN: Self = Self(1 << 15);
    pub const DELEGATE_FRAME: Self = Self(1 << 16);
    pub const ALL: Self = Self(u32::MAX);
    pub fn contains(self, bits: Self) -> bool {
        self.0 & bits.0 == bits.0
    }

    /// Raw bits for a checkpoint record; restore only through `from_bits`.
    pub fn bits(self) -> u32 { self.0 }
    pub fn from_bits(bits: u32) -> Self { Self(bits) }
}
impl std::ops::BitOr for Rights {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Vacant,
    Running,
    PendingGrace,
    InGrace,
    Draining,
}

#[derive(Default, Clone)]
struct Slot {
    awaiting: Option<(Handle, u64)>,
    /// The staged child of a `sleep`: source FIRE was withdrawn by the sleep's
    /// own `stop fire`, so COMMIT is enough to activate the child. Cleared
    /// with `awaiting`; never set for an ordinary `new self` child.
    awaiting_commit_only: bool,
    paused: bool,
    /// The host stopped the emission of this generation without retiring it:
    /// no new round and no Grace round, the rounds in flight finish, the slot
    /// stays taken until `delete`, expiry or a full stop.
    stopped: bool,
    freshness: tools::Freshness,
    guards: tools::Guards,
    completed: tools::Completed,
    recipe: Option<std::sync::Arc<prompt::Recipe>>,
    generation: u64,
    ring: Ring,
    grants: Vec<(Target, entries::CallGrant)>,
    // A checkpoint can be inspected or restored before a program is installed.
    // Bind its denials at export time, never on the delivery hot path.
    unbound_denials: Vec<checkpoint::EntryDenialCheckpoint>,
    frame_authority: Option<programs::Cancellation>,
    blocked: u32,
    latest_decision: u64,
    state: State,
    rights: Rights,
    active: usize,
    cancellation: Option<programs::Cancellation>,
    #[cfg(windows)]
    stop: Option<std::sync::Arc<isolation::Stop>>,
    schedule: Option<ScheduleState>,
    inference: inference::Profile,
    /// Effective configuration of a contract-configured instance. Legacy slots
    /// keep `schedule` instead and never carry a configuration.
    config: Option<Arc<TriggerConfig>>,
    /// Compiled from the effective snapshot, never the parked candidate.
    dispatch: Option<triggers::plan::DispatchPlan>,
    /// Replacement waiting for the in-flight rounds of this slot to drain.
    pending: Option<(Arc<TriggerConfig>, ConfigVersion)>,
    /// RUN was revoked in this generation, even while a model target did not
    /// hold it. A parked or later switch to a program target must not hand the
    /// executable right back: revocation is monotonic within a generation.
    run_revoked: bool,
    /// An explicit full revocation cancels this generation's in-flight model
    /// rounds. Expiry can also leave an empty mask after a RUN-only revoke.
    /// No checkpoint field is needed: in-flight rounds are never restored.
    fully_revoked: bool,
    /// Version of the effective configuration.
    version: ConfigVersion,
    /// Rounds started so far; Grace rounds do not count.
    fires: u64,
    last_fire_us: Option<u64>,
    created_at_us: u64,
    updated_at_us: u64,
    last_error: Option<String>,
    /// Scheduler-private state of a contract-configured instance.
    runtime: ConfigRuntime,
    /// Final checks the configuration binds to each action entry.
    guard_specs: Vec<(entries::Builtin, contract::config::GuardSpec)>,
    /// Carried state of the last round started from this slot, reused while the
    /// profile and the configuration stay the same.
    carried: Option<Arc<Carried>>,
    /// Why a contract-configured instance was taken out of service.
    terminal: Option<Status>,
    /// When the instance was taken out of service, `0` when the retiring call
    /// did not carry a timestamp.
    terminal_at: u64,
    /// Who took the instance out of service.
    terminal_by: Option<Actor>,
    terminal_reported: bool,
}
impl Slot {
    /// Definition named by the latest accepted version. Calls already in
    /// flight still belong to the effective configuration in `self.config`.
    fn latest_config(&self) -> Option<&Arc<TriggerConfig>> {
        self.pending.as_ref().map(|(config, _)| config).or(self.config.as_ref())
    }

    /// Whether this live slot runs the given program revision.
    pub(crate) fn bound_to(&self, id: u64) -> bool {
        self.state != State::Vacant
            && match (&self.config, &self.schedule) {
                (Some(c), _) => c.target.program.as_ref().is_some_and(|p| p.id == id),
                (None, Some(p)) => p.config.target.program_id() == Some(id),
                (None, None) => false,
            }
    }
    fn revoke_frames(&mut self) {
        if let Some(token) = self.frame_authority.take() {
            token.cancel();
        }
    }
    /// Invalidate every named-call grant this slot issued. Delivered child turns
    /// hold clones of these tokens, so cancelling fences queued and in-flight calls.
    fn revoke_calls(&mut self) {
        // An existing turn can still hold SIGNAL while its source drains.
        // Do not turn an explicit denial back into an unconfigured entry.
        for (_, grant) in &mut self.grants {
            grant.cancel();
            *grant = entries::CallGrant::Revoked;
        }
    }
    fn cancel(&mut self) {
        self.revoke_frames();
        self.rights = Rights::default();
        self.revoke_calls();
        if let Some(flag) = &self.cancellation {
            flag.cancel();
        }
        self.retire();
        #[cfg(windows)]
        if let Some(stop) = &self.stop {
            stop.request();
        }
    }
    /// Record why a contract-configured instance stops. The first reason wins.
    pub(crate) fn mark(&mut self, status: Status) {
        if self.config.is_some() && self.terminal.is_none() {
            self.terminal = Some(status);
        }
    }
    /// Losing FIRE stops scheduling. The retired generation must not keep answering
    /// through the calls it already issued.
    fn retire(&mut self) {
        self.mark(Status::Revoked);
        self.stop();
    }
    /// Stop scheduling without recording a terminal status: the natural end of
    /// a lifecycle leaves no status behind.
    pub(crate) fn stop(&mut self) {
        self.awaiting = None;
        self.awaiting_commit_only = false;
        self.rights.0 &= !Rights::FIRE.0;
        self.revoke_calls();
        self.pending = None;
        self.state = if self.active == 0 {
            self.revoke_frames();
            State::Vacant
        } else {
            State::Draining
        };
    }
    /// Take a generation out of service at once, with rounds still in flight:
    /// they end as stale when they return, because their generation is gone.
    pub(crate) fn retire_now(&mut self) {
        self.retire();
        if self.state == State::Draining {
            self.active = 0;
            self.state = State::Vacant;
            self.revoke_frames();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Silent,
    Renew,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Continued,
    Stopped,
    ScheduleGrace,
    Stale,
}

/// The command receipt for a parked edit is observable immediately. Only
/// the later installation can change admission. Keep this distinction in
/// the queue, outside the public event and checkpoint formats.
struct QueuedConfigEvent {
    event: ConfigEvent,
    parked: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SchedulerModelKey {
    provider: Option<String>,
    model: Option<String>,
}

impl SchedulerModelKey {
    fn new(provider: Option<&str>, model: Option<&str>) -> Self {
        Self {
            provider: provider.map(str::to_owned),
            model: model.map(str::to_owned),
        }
    }
}

pub struct Kernel {
    // Immutable pixels may be shared by independently authorized deployers
    // of this kernel. No worker handles or permissions live in this cache.
    #[cfg(windows)]
    program_mappings: frames::ProgramMappings,
    admission: Option<admission::Admission>,
    id: u64,
    slots: Vec<Slot>,
    /// Slots that have carried a legacy schedule or an activated contract.
    /// The vector is append-only for the kernel lifetime, so steady-state
    /// scheduler passes avoid walking unused capacity while slot reuse keeps
    /// its existing generation checks.
    scheduler_slots: Vec<usize>,
    /// Static partitions rebuilt when a scheduler slot or effective
    /// configuration changes. Steady-state passes select timer, model and
    /// expiry candidates without rebuilding these collections.
    scheduler_timer_slots: Vec<usize>,
    scheduler_model_slots: HashMap<SchedulerModelKey, Vec<usize>>,
    scheduler_expiry_slots: BTreeMap<u64, Vec<usize>>,
    subscriptions: triggers::subscriptions::Subscriptions,
    tools: tools::Tools,
    programs: std::collections::HashMap<u64, programs::Program>,
    /// Host wake hint for new work or a permit returned to a waiting program.
    program_queue_epoch: u64,
    sequence: u64,
    /// Latest monotonic timestamp the host injected. Stamps turns that carry no
    /// trigger of their own.
    clock: u64,
    /// Configuration and lifecycle events of contract-configured instances.
    events: VecDeque<QueuedConfigEvent>,
    /// Additive periodic-tick ledger observations, drained by the host.
    tick_events: VecDeque<crate::triggers::TickEvent>,
    /// Additive broadcast-event merge/drop receipts, drained by the host.
    event_notices: VecDeque<crate::triggers::EventNotice>,
    /// Tools the host offers to configurations, by name.
    catalog: Vec<(String, prompt::Offer)>,
    /// Host-declared core tools for contract model recipes. `None` leaves the
    /// kernel's own callers unfiltered; a host sets the names whose handlers
    /// it actually wires, so a model-created child or a retargeted old prefix
    /// never advertises a tool the host cannot execute.
    core_filter: Option<Arc<BTreeSet<String>>>,
    /// The rounds that were started and not completed yet, by source and
    /// sequence. The value counts accepted program actions for this invocation.
    /// All handles to a round share one budget and one completion.
    inflight: std::collections::HashMap<(Handle, u64), u32>,
}

impl Kernel {
    pub fn new(capacity: usize) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .expect("kernel id overflow");
        let mut kernel = Self {
            #[cfg(windows)]
            program_mappings: Default::default(),
            admission: None,
            id,
            tools: tools::Tools::default(),
            programs: Default::default(),
            scheduler_slots: Vec::new(),
            scheduler_timer_slots: Vec::new(),
            scheduler_model_slots: HashMap::new(),
            scheduler_expiry_slots: BTreeMap::new(),
            program_queue_epoch: 0,
            slots: vec![Slot::default(); capacity],
            subscriptions: Default::default(),
            sequence: 0,
            clock: 0,
            events: VecDeque::new(),
            tick_events: VecDeque::new(),
            event_notices: VecDeque::new(),
            catalog: Vec::new(),
            core_filter: None,
            inflight: Default::default(),
        };
        kernel.install_program(
            entries::KERNEL_ID,
            programs::Limits {
                concurrency: std::num::NonZeroUsize::MAX,
                pending_per_trigger: std::num::NonZeroUsize::new(128).unwrap(),
                default: programs::Policy::Parallel,
                rights: Rights::ALL,
            },
        );
        kernel
    }

    pub fn register(&mut self, index: usize, rights: Rights) -> Option<Handle> {
        let s = self.slots.get_mut(index)?;
        if s.state != State::Vacant || !rights.contains(Rights::FIRE) {
            return None;
        }
        self.settle();
        let s = &mut self.slots[index];
        let generation = s.generation.checked_add(1)?;
        let old = Handle {
            kernel: self.id,
            slot: index,
            generation: s.generation,
        };
        self.subscriptions.replace(old, s.config.as_deref(), None);
        s.generation = generation;
        s.paused = false;
        s.stopped = false;
        s.awaiting = None;
        s.awaiting_commit_only = false;
        s.ring = Ring::Reactor;
        s.freshness = Default::default();
        s.guards = Default::default();
        s.completed.clear();
        s.state = State::Running;
        s.rights = rights;
        s.inference = Default::default();
        s.recipe = None;
        s.schedule = None;
        s.config = None;
        s.dispatch = None;
        s.pending = None;
        s.run_revoked = false;
        s.fully_revoked = false;
        s.version = ConfigVersion::FIRST;
        s.fires = 0;
        s.last_fire_us = None;
        s.created_at_us = 0;
        s.updated_at_us = 0;
        s.last_error = None;
        s.runtime = ConfigRuntime::default();
        s.guard_specs = Vec::new();
        s.carried = None;
        s.terminal = None;
        s.terminal_at = 0;
        s.terminal_by = None;
        s.terminal_reported = false;
        s.revoke_calls();
        s.grants.clear();
        s.unbound_denials.clear();
        s.frame_authority = None;
        s.blocked = 0;
        s.cancellation = None;
        #[cfg(windows)]
        {
            s.stop = None;
        }
        if !self.scheduler_slots.contains(&index) {
            self.scheduler_slots.push(index);
        }
        let generation = s.generation;
        self.rebuild_scheduler_partitions();
        Some(Handle {
            kernel: self.id,
            slot: index,
            generation,
        })
    }

    /// Candidate slots for scheduler and expiry passes. The index is updated
    /// when a legacy schedule or contract configuration is installed and is
    /// intentionally append-only, so a retired slot can be reused without
    /// invalidating any borrowed candidate list.
    pub(crate) fn scheduler_slots(&self) -> &[usize] {
        &self.scheduler_slots
    }

    pub(crate) fn scheduler_timer_slots(&self) -> &[usize] {
        &self.scheduler_timer_slots
    }

    pub(crate) fn scheduler_model_slots(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> &[usize] {
        self.scheduler_model_slots
            .get(&SchedulerModelKey::new(provider, model))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn scheduler_expiry_deadline(&self, now: u64) -> Option<u64> {
        self.scheduler_expiry_slots
            .range((now.saturating_add(1))..)
            .find_map(|(&at, slots)| {
                slots
                    .iter()
                    .copied()
                    .any(|index| {
                        self.slots.get(index).is_some_and(|slot| {
                            slot.state != State::Vacant && slot.expiry_us() == Some(at)
                        })
                    })
                    .then_some(at)
            })
    }

    #[allow(dead_code)]
    pub(crate) fn scheduler_partition_counts(&self) -> (usize, usize, usize) {
        (
            self.scheduler_model_slots.len(),
            self.scheduler_expiry_slots.len(),
            self.scheduler_timer_slots.len(),
        )
    }

    pub(crate) fn index_scheduler_slot(&mut self, index: usize) {
        if !self.scheduler_slots.contains(&index) {
            self.scheduler_slots.push(index);
        }
        self.rebuild_scheduler_partitions();
    }

    pub(crate) fn rebuild_scheduler_partitions(&mut self) {
        self.scheduler_timer_slots.clear();
        self.scheduler_model_slots.clear();
        self.scheduler_expiry_slots.clear();
        for &index in &self.scheduler_slots {
            let Some(slot) = self.slots.get(index) else { continue };
            let is_timer = slot
                .dispatch
                .as_ref()
                .is_some_and(|plan| {
                    matches!(
                        plan.source,
                        contract::config::SourceKind::Once | contract::config::SourceKind::Periodic
                    )
                })
                || slot.schedule.is_some();
            if is_timer {
                self.scheduler_timer_slots.push(index);
            }
            if let Some(config) = slot.config.as_deref() {
                let key = SchedulerModelKey::new(
                    config.inference.provider.as_deref(),
                    config.inference.model.as_deref(),
                );
                self.scheduler_model_slots.entry(key).or_default().push(index);
                if let Some(expiry) = config.limits.expires_at_us {
                    self.scheduler_expiry_slots
                        .entry(expiry)
                        .or_default()
                        .push(index);
                }
            } else if let Some(schedule) = &slot.schedule {
                self.scheduler_expiry_slots
                    .entry(schedule.config.expires_us)
                    .or_default()
                    .push(index);
            }
        }
    }

    fn lookup(&self, h: Handle) -> Option<&Slot> {
        self.slots.get(h.slot).filter(|s| {
            h.kernel == self.id && s.generation == h.generation && s.state != State::Vacant
        })
    }

    /// Trusted host only. Name a tool a configuration may inject through
    /// `input.tools.tail` or a `tools` block.
    pub fn define_tool(&mut self, name: impl Into<String>, offer: prompt::Offer) {
        let name = name.into();
        self.catalog.retain(|(n, _)| *n != name);
        self.catalog.push((name, offer));
    }

    /// Trusted host only. Restrict contract model recipes to these core tool
    /// names. `None` clears the restriction (plain kernel callers).
    pub fn set_core_filter(&mut self, names: Option<Arc<BTreeSet<String>>>) {
        self.core_filter = names;
    }

    /// Check immediately before each effect, including queued or local program actions.
    pub fn permits(&self, h: Handle, bits: Rights) -> bool {
        self.lookup(h).is_some_and(|s| s.rights.contains(bits))
    }
    /// Trusted host: the rights currently held by a live instance generation.
    pub fn rights(&self, h: Handle) -> Option<Rights> {
        self.lookup(h).map(|s| s.rights)
    }
    /// Trusted host: the effective configuration version of a live instance.
    pub fn config_version(&self, h: Handle) -> Option<u64> {
        self.lookup(h).map(|s| s.version.get())
    }

    pub fn ring(&self, h: Handle) -> Option<Ring> {
        self.lookup(h).map(|s| s.ring)
    }
    fn may_manage(&self, caller: &Turn, target: Handle) -> bool {
        self.can_execute(caller)
            && self
                .ring(target)
                .is_some_and(|ring| caller.ring.may_manage(ring))
    }

    /// Stamps the turn with the latest time the host injected, so its freshness
    /// deadline is not already in the past.
    pub fn dispatch(&mut self, h: Handle) -> Option<Turn> {
        let s = self.lookup(h)?;
        if self.admission.is_some() || s.schedule.is_some() || s.config.is_some() {
            return None;
        }
        let now = self.clock;
        self.start(h, false, now, now)
    }
    pub fn dispatch_grace(&mut self, h: Handle) -> Option<Turn> {
        let s = self.lookup(h)?;
        if self.admission.is_some() || s.schedule.is_some() || s.config.is_some() {
            return None;
        }
        let now = self.clock;
        self.start(h, true, now, now)
    }

    fn start(&mut self, h: Handle, grace: bool, now: u64, opportunity_us: u64) -> Option<Turn> {
        let expected = if grace {
            State::PendingGrace
        } else {
            State::Running
        };
        let s = self.lookup(h)?;
        // A confirmation instance starts its Grace round from Running.
        let confirmation = grace
            && s.state == State::Running
            && s.config.as_ref().is_some_and(|c| c.lifecycle.grace);
        if (s.state != expected && !confirmation) || s.paused || s.awaiting.is_some() {
            return None;
        }
        let sequence = self.sequence.checked_add(1)?;
        self.clock = self.clock.max(now);
        let target = match self.slots[h.slot].config.as_ref() {
            Some(config) => self.target_of(config)?,
            None => self.slots[h.slot].schedule.map_or(Target::Llm, |p| p.config.target),
        };
        let s = &mut self.slots[h.slot];
        let carried = match &s.carried {
            Some(c) if c.current(s.inference, s.config.as_ref()) => c.clone(),
            _ => {
                let c = Arc::new(Carried {
                    inference: s.inference,
                    config: s.config.clone(),
                    caller: None,
                });
                s.carried = Some(c.clone());
                c
            }
        };
        s.active += 1;
        if grace {
            s.state = State::InGrace;
        }
        self.sequence = sequence;
        self.inflight.insert((h, sequence), 0);
        Some(Turn {
            fired_us: now,
            opportunity_us,
            evidence_us: None,
            evidence_deadline_us: None,
            evidence_generation: None,
            recipe: s.recipe.clone(),
            renew_requested: false,
            collected: false,
            staged: false,
            macro_sent: false,
            source: h,
            ring: s.ring,
            sequence,
            grace,
            target,
            depth: 0,
            grant: None,
            signal: None,
            cancellation: s.cancellation.clone(),
            carried,
        })
    }

    /// None denotes the trusted host. Never deserialize caller identity from model input.
    /// Policy must authorize the entire mask. Changes are monotonic for this generation.
    pub fn revoke(
        &mut self,
        caller: Option<&Turn>,
        target: Handle,
        bits: Rights,
        allowed: impl FnOnce(Option<Handle>, Handle, Rights) -> bool,
    ) -> bool {
        if !self.can_revoke(caller, target, bits, allowed) {
            return false;
        }
        let terminal = bits.contains(Rights::FIRE)
            || (bits.contains(Rights::RUN)
                && self
                    .slots
                    .get(target.slot)
                    .is_some_and(|s| s.cancellation.is_some()));
        if terminal {
            self.discard_pending_offer(target.slot, self.clock, "revoked");
            // FIRE (or executable RUN on a cancellable generation) takes the
            // instance out of service; settle CatchUp debt explicitly at this
            // terminal entry. Other revocations keep the generation and must
            // leave its debt untouched.
            self.settle_catch_up_debt_at_terminal(target.slot, self.clock, "revoked");
        }
        let s = &mut self.slots[target.slot];
        s.fully_revoked |= bits == Rights::ALL;
        if bits.contains(Rights::RUN) {
            s.run_revoked = true;
        }
        if s.config.is_some() && s.terminal.is_none() {
            s.updated_at_us = self.clock;
            // Only a revocation that takes the instance out of service is the
            // actor of its end; the first end is never re-timed or re-attributed.
            if terminal {
                s.terminal_at = self.clock;
                s.terminal_by = Some(match caller {
                    Some(t) => Actor::Trigger(crate::harness::id(t.source)),
                    None => Actor::Host,
                });
            }
        }
        if bits.contains(Rights::RUN) && s.cancellation.is_some() {
            s.cancel();
            return true;
        }
        s.rights.0 &= !bits.0;
        if bits.0 & (Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL | Rights::RUN).0 != 0 {
            s.revoke_frames();
        }
        s.grants.retain(|(t, g)| {
            if matches!(g, entries::CallGrant::Revoked) {
                return true;
            }
            let keep = s.rights.contains(Rights::SIGNAL)
                && !matches!(t, Target::Kernel(b) if !s.rights.contains(b.rights()));
            if !keep {
                g.cancel();
            }
            keep
        });
        if bits.contains(Rights::FIRE) {
            s.retire();
        }
        true
    }

    /// The gates of `revoke`, without the change: whether it would take these
    /// bits away from this instance right now.
    pub(crate) fn can_revoke(
        &self,
        caller: Option<&Turn>,
        target: Handle,
        bits: Rights,
        allowed: impl FnOnce(Option<Handle>, Handle, Rights) -> bool,
    ) -> bool {
        if bits.0 == 0 || self.lookup(target).is_none() {
            return false;
        }
        let source = caller.map(Turn::source);
        !(caller.is_some_and(|t| !self.may_manage(t, target))
            || source.is_some_and(|h| !self.permits(h, Rights::REVOKE))
            || !allowed(source, target, bits))
    }
    /// Whether taking the RUN bit away ends this instance: the kernel cancels
    /// an instance that is not a model target. This is the slot's own state,
    /// which a parked replacement does not change yet.
    pub(crate) fn ends_on_run_revocation(&self, h: Handle) -> bool {
        self.lookup(h).is_some_and(|s| s.cancellation.is_some())
    }

    /// A transport failure does not count as silence.
    pub fn fail(&mut self, turn: Turn) {
        let _ = self.try_fail(turn);
    }
    pub fn finish(&mut self, turn: Turn, decision: Decision) -> Outcome {
        self.try_finish(turn, decision).unwrap_or(Outcome::Stale)
    }
    /// `fail` for a host that wants the turn back when the kernel refuses it.
    /// A turn the host took out of its stream is refused and returned
    /// unchanged: it belongs to that round until `restore_stream_turn`.
    pub fn try_fail(&mut self, turn: Turn) -> Result<(), Turn> {
        if self.tools.holds_taken(turn.sequence, turn.source) {
            return Err(turn);
        }
        self.complete(turn, None);
        Ok(())
    }
    /// `finish` for a host that wants the turn back when the kernel refuses it.
    pub fn try_finish(&mut self, turn: Turn, decision: Decision) -> Result<Outcome, Turn> {
        if self.tools.holds_taken(turn.sequence, turn.source) {
            return Err(turn);
        }
        Ok(self.complete(turn, Some(decision)))
    }

    fn release_active(&mut self, source: Handle) -> bool {
        let s = &mut self.slots[source.slot];
        let Some(active) = s.active.checked_sub(1) else {
            return false;
        };
        s.active = active;
        if s.active == 0 {
            s.completed.clear();
        }
        if s.state == State::Draining {
            s.retire();
            return true;
        }
        if s.active == 0 && s.pending.is_some() {
            self.activate_pending(source.slot);
        }
        false
    }
    fn complete(&mut self, turn: Turn, decision: Option<Decision>) -> Outcome {
        if self.tools.holds_taken(turn.sequence, turn.source) {
            // The host holds this turn in a taken stream: nothing is released
            // and nothing is decided until it comes back.
            return Outcome::Stale;
        }
        if self.inflight.remove(&(turn.source, turn.sequence)).is_none() {
            // This round was completed already, through another handle to it:
            // completing it twice releases nothing a second time.
            return Outcome::Stale;
        }
        if turn.staged {
            self.resolve_children(&turn, None);
        }
        if self.lookup(turn.source).is_none() {
            // A round whose generation is gone gives back what it held.
            self.return_permit(&turn);
            if let Some(a) = &mut self.admission {
                a.release(&turn);
            }
            return Outcome::Stale;
        }
        let automatic = turn.executor_only();
        let decision = if turn.cancelled() {
            None
        } else if automatic {
            decision.map(|_| Decision::Renew)
        } else {
            decision
        };
        self.return_permit(&turn);
        if let Some(a) = &mut self.admission {
            a.release(&turn);
        }
        if self.release_active(turn.source) {
            return Outcome::Stopped;
        }
        if self.slots[turn.source.slot].config.is_some() {
            return self.complete_config(turn, decision);
        }
        let s = &mut self.slots[turn.source.slot];
        if s.latest_decision >= turn.sequence
            || (turn.grace && s.state != State::InGrace)
            || (!turn.grace && s.state != State::Running)
        {
            if s.active == 0
                && s.state == State::Running
                && s.schedule.is_some_and(|p| p.remaining == 0)
            {
                s.retire();
            }
            return Outcome::Stale;
        }
        let exhausted = s.schedule.is_some_and(|p| p.remaining == 0);
        if exhausted && decision != Some(Decision::Silent) && (s.active == 0 || turn.grace) {
            s.retire();
            return Outcome::Stopped;
        }
        if decision.is_none() && !turn.grace {
            return Outcome::Continued;
        }
        s.latest_decision = turn.sequence;
        match decision {
            Some(Decision::Renew) if automatic || s.rights.contains(Rights::RENEW) => {
                s.state = State::Running;
                Outcome::Continued
            }
            Some(Decision::Silent) if !turn.grace => {
                s.state = State::PendingGrace;
                Outcome::ScheduleGrace
            }
            _ => {
                s.retire();
                Outcome::Stopped
            }
        }
    }
}

#[cfg(windows)]
pub mod isolation;
#[cfg(windows)]
pub mod managed;
#[cfg(feature = "ureq")]
pub mod resident;
pub mod targets;
pub mod tracking;
pub mod vision;

#[cfg(test)]
mod scheduler_index_tests {
    use super::{ConfigVersion, Kernel, Rights, Ring};
    use crate::triggers::{Source, Target, Trigger};
    use std::num::NonZeroU32;

    #[test]
    fn legacy_timer_registration_populates_static_partitions() {
        let mut kernel = Kernel::new(1);
        let trigger = Trigger {
            target: Target::Llm,
            source: Source::Once { at_us: 10 },
            expires_us: 100,
            max_fires: NonZeroU32::new(1).unwrap(),
            policy: None,
        };
        kernel
            .register_in_ring(Ring::Reactor, 0, Rights::FIRE, trigger)
            .expect("legacy timer registration");
        assert_eq!(kernel.scheduler_partition_counts(), (0, 1, 1));
        assert_eq!(kernel.scheduler_expiry_deadline(10), Some(100));
    }

    #[test]
    fn model_partition_keeps_provider_and_model_routes_separate() {
        let mut kernel = Kernel::new(2);
        let mut first = crate::contract::TriggerConfig::default();
        first.source.kind = crate::contract::config::SourceKind::Once;
        first.source.at_ms = Some(1);
        first.limits.expires_at_us = Some(100_000);
        first.inference.provider = Some("deepseek".to_owned());
        first.inference.model = Some("deepseek-chat".to_owned());
        let mut second = first.clone();
        second.inference.model = Some("deepseek-reasoner".to_owned());
        kernel
            .register_config(
                0,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(first),
                0,
            )
            .expect("first route");
        kernel
            .register_config(
                1,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(second),
                0,
            )
            .expect("second route");
        assert_eq!(kernel.scheduler_partition_counts(), (2, 1, 2));
        assert_eq!(
            kernel.scheduler_model_slots(Some("deepseek"), Some("deepseek-chat")),
            &[0]
        );
        assert_eq!(
            kernel.scheduler_model_slots(Some("deepseek"), Some("deepseek-reasoner")),
            &[1]
        );
    }

    #[test]
    fn expiry_index_matches_slot_scan_after_config_edit() {
        let mut kernel = Kernel::new(1);
        let mut config = crate::contract::TriggerConfig::default();
        config.source.kind = crate::contract::config::SourceKind::Once;
        config.source.at_ms = Some(1);
        config.limits.expires_at_us = Some(100_000);
        config.inference.provider = Some("deepseek".to_owned());
        config.inference.model = Some("deepseek-chat".to_owned());
        let handle = kernel
            .register_config(
                0,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(config.clone()),
                0,
            )
            .expect("config route");
        let scan = kernel
            .scheduler_slots()
            .iter()
            .filter_map(|&index| kernel.slots[index].expiry_us())
            .filter(|&at| at > 10)
            .min();
        assert_eq!(kernel.scheduler_expiry_deadline(10), scan);

        let mut edited = config;
        edited.limits.expires_at_us = Some(200_000);
        kernel
            .replace_config(
                handle,
                std::sync::Arc::new(edited),
                ConfigVersion::new(2).unwrap(),
                10,
            )
            .expect("config edit");
        assert_eq!(kernel.scheduler_expiry_deadline(10), Some(200_000));
    }

    #[test]
    fn slot_reuse_rebuilds_model_and_expiry_buckets() {
        let mut kernel = Kernel::new(1);
        let mut first = crate::contract::TriggerConfig::default();
        first.source.kind = crate::contract::config::SourceKind::Once;
        first.source.at_ms = Some(1);
        first.limits.expires_at_us = Some(100_000);
        first.inference.provider = Some("deepseek".to_owned());
        first.inference.model = Some("deepseek-chat".to_owned());
        kernel
            .register_config(
                0,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(first),
                0,
            )
            .expect("first route");
        kernel.slots[0].retire_now();
        let mut second = crate::contract::TriggerConfig::default();
        second.source.kind = crate::contract::config::SourceKind::Once;
        second.source.at_ms = Some(1);
        second.limits.expires_at_us = Some(300_000);
        second.inference.provider = Some("deepseek".to_owned());
        second.inference.model = Some("deepseek-reasoner".to_owned());
        kernel
            .register_config(
                0,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(second),
                0,
            )
            .expect("reused route");
        assert!(kernel.scheduler_model_slots(Some("deepseek"), Some("deepseek-chat")).is_empty());
        assert_eq!(
            kernel.scheduler_model_slots(Some("deepseek"), Some("deepseek-reasoner")),
            &[0]
        );
        assert_eq!(kernel.scheduler_expiry_deadline(100_000), Some(300_000));
        assert!(kernel.slots[0].terminal.is_none());
    }

    #[test]
    fn retired_slot_does_not_keep_an_expiry_wake() {
        let mut kernel = Kernel::new(1);
        let mut config = crate::contract::TriggerConfig::default();
        config.source.kind = crate::contract::config::SourceKind::Once;
        config.source.at_ms = Some(1);
        config.limits.expires_at_us = Some(100_000);
        kernel
            .register_config(
                0,
                Ring::Reactor,
                Rights::FIRE,
                std::sync::Arc::new(config),
                0,
            )
            .expect("expiring route");
        assert_eq!(kernel.scheduler_expiry_deadline(0), Some(100_000));
        kernel.slots[0].retire_now();
        assert_eq!(kernel.scheduler_expiry_deadline(0), None);
    }
}

