//! Host-published, ranked candidates. One ledger per logical task, shared by
//! every authorized trigger. No model-provided coordinates or identity keys.
//!
//! Two kinds of set share this module. A published set ([`TargetSet::new`])
//! serves the snapshot the host published last. A dynamic set
//! ([`TargetSet::with_source`]) asks a [`CandidateSource`] for the current
//! members when the pointer is reserved, deduplicates by a caller-supplied
//! [`TaskKey`] and consumes a member only after the host confirms success.
use crate::{Handle, Kernel, Turn, roi::Roi, tools::Stream, tracking::Identity};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

/// Ledger capacity. The oldest consumed identity is recycled at the limit, so a
/// long-lived set never stops serving any-click.
const TAKEN_LIMIT: usize = 65536;
/// Most members one observation may carry.
const MEMBER_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub id: Identity,
    pub bounds: Roi,
}
impl Candidate {
    pub fn center(self) -> (i32, i32) {
        let (w, h) = self.bounds.dimensions();
        self.bounds.desktop(w / 2, h / 2).unwrap()
    }
}

#[derive(Default)]
struct State {
    version: u64,
    captured: u64,
    items: Vec<Candidate>,
    // Entries cover both pending effects and consumed identities.
    taken: HashSet<Identity>,
    // Identities held by an outstanding lease. Never recycled while in flight.
    leased: HashSet<Identity>,
    // Reservation order, oldest first.
    order: VecDeque<Identity>,
}
impl State {
    /// Free the oldest consumed identity. An identity with an outstanding lease is
    /// never recycled, so an in-flight effect is never reserved twice.
    fn recycle(&mut self) -> bool {
        let mut i = 0;
        while i < self.order.len() {
            let id = self.order[i];
            if !self.taken.contains(&id) {
                self.order.remove(i);
            } else if self.leased.contains(&id) {
                i += 1;
            } else {
                self.order.remove(i);
                self.taken.remove(&id);
                return true;
            }
        }
        false
    }
    /// Drop log entries whose identity was released again.
    fn compact(&mut self) {
        let Self { order, taken, .. } = self;
        order.retain(|id| taken.contains(id));
    }
}

/// One member of a dynamic set, as the source reports it right now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Member {
    /// Trusted identity: instance namespace, object number, object generation.
    pub id: Identity,
    pub bounds: Roi,
    /// Present but not actionable. It keeps its identity continuity.
    pub visible: bool,
}

/// The scene the members belong to. A change of either part resets the set.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Scene {
    /// Page or application instance. Every member identity carries the same one.
    pub namespace: u64,
    /// Scene generation inside the instance: navigation, level restart, reload.
    pub epoch: u64,
}

/// Current members of a dynamic set, in preference order.
#[derive(Clone, Debug)]
pub struct Observation {
    pub scene: Scene,
    /// Host revision of this observation. It never rewinds over the life of the
    /// set, across scenes included, and a repeated version must repeat the same
    /// observation.
    pub version: u64,
    /// Host monotonic time of the observation. It never goes backwards.
    pub captured_us: u64,
    pub members: Vec<Member>,
}

/// Latest observation provider, evaluated when the pointer is reserved.
/// `observe` runs under the set lock: keep it short, never block, never
/// capture or run inference, and never call back into the set.
pub trait CandidateSource: Send + Sync {
    /// `None` means no usable observation; the last snapshot is kept.
    fn observe(&self, now: u64) -> Option<Observation>;
}
impl<F> CandidateSource for F
where
    F: Fn(u64) -> Option<Observation> + Send + Sync,
{
    fn observe(&self, now: u64) -> Option<Observation> {
        (self)(now)
    }
}

/// Bounds of one dynamic ledger. Every limit must be greater than zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LedgerLimits {
    /// A reservation not settled within this time is released, or quarantined
    /// when its effect may already have happened.
    pub lease_ttl_us: u64,
    /// A task key idle for this long drops its consumed identities, once it has
    /// nothing in flight and nothing quarantined.
    pub task_ttl_us: u64,
    /// Consumed identities per task key. The oldest is forgotten first.
    pub consumed_limit: usize,
    /// Identities per task key that may wait for a host decision. In-flight
    /// reservations count toward it, and reservations fail closed while it is full.
    pub quarantine_limit: usize,
    /// Task keys retained by one set. The least recently active idle key is
    /// evicted first, then the earliest entry, then the smallest key. Keys with
    /// quarantined or in-flight members are never evicted.
    pub task_limit: usize,
}
impl LedgerLimits {
    pub fn new(lease_ttl_us: u64, task_ttl_us: u64) -> Self {
        Self {
            lease_ttl_us,
            task_ttl_us,
            consumed_limit: 4096,
            quarantine_limit: 64,
            task_limit: 64,
        }
    }
    fn valid(&self) -> bool {
        self.lease_ttl_us > 0
            && self.task_ttl_us > 0
            && self.consumed_limit > 0
            && self.quarantine_limit > 0
            && self.task_limit > 0
    }
}

/// Logical task key. Every trigger and round that presents the same key in the
/// same scope, set and scene shares one ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TaskKey {
    pub scope: u64,
    pub id: u64,
}

/// Host decision on a started effect. Nothing is consumed or released without it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Receipt {
    /// The host confirmed the effect. It consumes only if the device also
    /// reported success; otherwise the member is quarantined.
    Success,
    /// The effect did not happen.
    Failure,
    /// The outcome is unknown.
    Uncertain,
}

/// Host decision on a quarantined member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resolution {
    /// The effect did happen: the member is consumed.
    Consumed,
    /// The effect did not happen: the member is free again.
    Released,
}

/// What a receipt or a quarantine resolution did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Consumed,
    Released,
    Quarantined,
    /// The reservation belonged to a previous scene. Nothing was recorded.
    Stale,
    /// No reservation or quarantined member matched.
    Unknown,
}

/// Why a member waits for a host decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuarantineReason {
    /// The host reported an uncertain outcome.
    Uncertain,
    /// The host confirmed success, but the device never reported success.
    SuccessWithoutDeviceSuccess,
    /// The device accepted the start and never reported.
    NoDeviceReport,
    /// The device reported success and the host never decided.
    Unconfirmed,
}

/// One quarantined member of a task key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuarantinedMember {
    pub id: Identity,
    /// Host time at which the member entered quarantine.
    pub since_us: u64,
    pub reason: QuarantineReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReservationState {
    /// Held for the device. No effect has started.
    Reserved,
    /// The device accepted the start. No device report yet.
    Started,
    /// The device reported. The host has not decided yet.
    Reported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReservationInfo {
    pub task: TaskKey,
    pub member: Identity,
    pub scene: Scene,
    pub state: ReservationState,
    pub device_reported: Option<bool>,
    pub expires_us: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LedgerStats {
    pub consumed: usize,
    pub quarantined: usize,
    /// Reservations in flight for this key in the current scene.
    pub held: usize,
    pub last_active_us: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub scene: Scene,
    pub version: u64,
    pub captured_us: u64,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Swept {
    /// Reservations freed because no effect can have happened.
    pub released: usize,
    /// Reservations of the current scene quarantined because the effect may have happened.
    pub quarantined: usize,
    /// Reservations of a previous scene dropped by timeout.
    pub stale: usize,
    /// Task keys whose consumed identities were dropped by the idle TTL.
    pub tasks: usize,
}

struct Reservation {
    task: TaskKey,
    member: Identity,
    scene: Scene,
    state: ReservationState,
    device: Option<bool>,
    expires: u64,
}

#[derive(Default)]
struct TaskLedger {
    consumed: HashSet<Identity>,
    // The same identities as `consumed`, oldest first.
    order: VecDeque<Identity>,
    quarantined: HashMap<Identity, QuarantinedMember>,
    created: u64,
    last_active: u64,
}
impl TaskLedger {
    /// An identity that reappeared after a gap is a different member.
    fn forget(&mut self, id: &Identity) {
        if self.consumed.remove(id) {
            self.order.retain(|c| c != id);
        }
    }
    fn consume(&mut self, id: Identity, limit: usize) {
        if self.consumed.contains(&id) {
            return;
        }
        if self.consumed.len() >= limit
            && let Some(oldest) = self.order.pop_front()
        {
            self.consumed.remove(&oldest);
        }
        self.consumed.insert(id);
        self.order.push_back(id);
    }
    fn clear(&mut self) {
        self.consumed.clear();
        self.order.clear();
        self.quarantined.clear();
    }
}

struct DynamicState {
    source: Arc<dyn CandidateSource>,
    limits: LedgerLimits,
    region: Roi,
    // Current snapshot age limit. Kept beside the region so a host that
    // changes viewport/age reconfigures both under the same ledger lock.
    age: u64,
    scene: Option<Scene>,
    version: u64,
    captured: u64,
    // Members of the last accepted observation.
    snapshot: Vec<Member>,
    tasks: HashMap<TaskKey, TaskLedger>,
    reservations: Vec<(Stream, Reservation)>,
    // Latest host time any operation saw. Stands in for operations without one.
    clock: u64,
}
impl DynamicState {
    fn guard(shared: &Mutex<Self>) -> MutexGuard<'_, Self> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// The device path never waits for another kernel's ledger.
    fn try_guard(shared: &Mutex<Self>) -> Option<MutexGuard<'_, Self>> {
        match shared.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn held(&self, task: TaskKey) -> usize {
        let scene = self.scene;
        self.reservations
            .iter()
            .filter(|(_, r)| r.task == task && Some(r.scene) == scene)
            .count()
    }
    fn blocked(&self, task: TaskKey, id: Identity) -> bool {
        let scene = self.scene;
        self.tasks
            .get(&task)
            .is_some_and(|l| l.consumed.contains(&id) || l.quarantined.contains_key(&id))
            || self
                .reservations
                .iter()
                .any(|(_, r)| r.task == task && Some(r.scene) == scene && r.member == id)
    }
    fn sound(&self, obs: &Observation) -> bool {
        let mut keys = HashSet::new();
        obs.members.len() <= MEMBER_LIMIT
            && obs.members.iter().all(|m| {
                m.id.namespace == obs.scene.namespace
                    && self.region.contains(m.bounds)
                    && keys.insert(m.id)
            })
    }

    /// Re-evaluate the source. `None` keeps the last snapshot and serves nothing.
    fn observe(&mut self, now: u64) -> Option<()> {
        let obs = self.source.observe(now)?;
        // Versions and capture times never rewind. A version that repeats must
        // repeat the same observation.
        if obs.version == 0
            || obs.version < self.version
            || obs.captured_us < self.captured
            || !self.sound(&obs)
        {
            return None;
        }
        if obs.version == self.version {
            let unchanged = Some(obs.scene) == self.scene
                && obs.captured_us == self.captured
                && obs.members == self.snapshot;
            return unchanged.then_some(());
        }
        if self.scene != Some(obs.scene) {
            // Nothing crosses a scene: no snapshot, no consumed, no quarantine.
            // Reservations of the old scene stay until a receipt or their timeout
            // and block nothing in the new one.
            self.scene = Some(obs.scene);
            self.snapshot.clear();
            self.tasks.clear();
        }
        // An object number that comes back after a gap without a new generation
        // is a different member: it inherits no consumed state. Quarantined and
        // in-flight identities keep blocking until the host decides.
        let previous: HashSet<Identity> = self.snapshot.iter().map(|m| m.id).collect();
        let appeared: Vec<Identity> = obs
            .members
            .iter()
            .map(|m| m.id)
            .filter(|id| !previous.contains(id))
            .collect();
        for ledger in self.tasks.values_mut() {
            for id in &appeared {
                ledger.forget(id);
            }
        }
        self.version = obs.version;
        self.captured = obs.captured_us;
        self.snapshot = obs.members;
        Some(())
    }

    /// Drop task keys that hold nothing and have nothing in flight.
    fn reap(&mut self) {
        let scene = self.scene;
        let Self {
            tasks,
            reservations,
            ..
        } = self;
        tasks.retain(|task, ledger| {
            !ledger.consumed.is_empty()
                || !ledger.quarantined.is_empty()
                || reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene)
        });
    }

    fn evict(&mut self) -> bool {
        let scene = self.scene;
        let victim = self
            .tasks
            .iter()
            .filter(|(task, ledger)| {
                ledger.quarantined.is_empty()
                    && !self
                        .reservations
                        .iter()
                        .any(|(_, r)| r.task == **task && Some(r.scene) == scene)
            })
            // Least recently active first, then the earliest entry, then the key:
            // the victim never depends on hash order.
            .min_by_key(|(task, ledger)| (ledger.last_active, ledger.created, task.scope, task.id))
            .map(|(task, _)| *task);
        victim.is_some_and(|task| self.tasks.remove(&task).is_some())
    }

    fn touch(&mut self, task: TaskKey, now: u64) -> bool {
        if !self.tasks.contains_key(&task)
            && self.tasks.len() >= self.limits.task_limit
            && !self.evict()
        {
            return false;
        }
        self.clock = self.clock.max(now);
        let created = self.tasks.get(&task).map_or(now, |l| l.created);
        let ledger = self.tasks.entry(task).or_default();
        ledger.created = created;
        ledger.last_active = now;
        true
    }

    fn quarantine(
        &mut self,
        task: TaskKey,
        member: Identity,
        scene: Scene,
        reason: QuarantineReason,
        now: u64,
    ) {
        if Some(scene) != self.scene {
            return;
        }
        self.tasks.entry(task).or_default().quarantined.insert(
            member,
            QuarantinedMember {
                id: member,
                since_us: now,
                reason,
            },
        );
    }

    fn consume(&mut self, task: TaskKey, member: Identity, scene: Scene, now: u64) {
        if Some(scene) != self.scene {
            return;
        }
        let limit = self.limits.consumed_limit;
        let ledger = self.tasks.entry(task).or_default();
        ledger.consume(member, limit);
        ledger.last_active = now;
    }

    /// Settle one reservation by the timeout rule. An effect that cannot have
    /// happened is released; one that may have happened is quarantined, never
    /// released and never retried.
    fn time_out(&mut self, r: Reservation, now: u64) -> Disposition {
        if Some(r.scene) != self.scene {
            return Disposition::Stale;
        }
        let reason = match (r.state, r.device) {
            (ReservationState::Reserved, _) | (ReservationState::Reported, Some(false)) => {
                return Disposition::Released;
            }
            (ReservationState::Started, _) => QuarantineReason::NoDeviceReport,
            (ReservationState::Reported, _) => QuarantineReason::Unconfirmed,
        };
        self.quarantine(r.task, r.member, r.scene, reason, now);
        Disposition::Quarantined
    }

    /// Apply a host receipt that arrived inside the lease.
    fn decide(&mut self, r: Reservation, receipt: Receipt, now: u64) -> Disposition {
        if Some(r.scene) != self.scene {
            return Disposition::Stale;
        }
        match receipt {
            // Consumption needs the device report and the host receipt together.
            Receipt::Success if r.device == Some(true) => {
                self.consume(r.task, r.member, r.scene, now);
                Disposition::Consumed
            }
            Receipt::Success => {
                self.quarantine(
                    r.task,
                    r.member,
                    r.scene,
                    QuarantineReason::SuccessWithoutDeviceSuccess,
                    now,
                );
                Disposition::Quarantined
            }
            Receipt::Failure => Disposition::Released,
            Receipt::Uncertain => {
                self.quarantine(r.task, r.member, r.scene, QuarantineReason::Uncertain, now);
                Disposition::Quarantined
            }
        }
    }

    /// Time out reservations and idle task keys.
    fn expire(&mut self, now: u64) -> Swept {
        self.clock = self.clock.max(now);
        let mut swept = Swept::default();
        let mut i = 0;
        while i < self.reservations.len() {
            if self.reservations[i].1.expires > now {
                i += 1;
                continue;
            }
            let (_, r) = self.reservations.remove(i);
            match self.time_out(r, now) {
                Disposition::Released => swept.released += 1,
                Disposition::Quarantined => swept.quarantined += 1,
                _ => swept.stale += 1,
            }
        }
        // An idle key keeps its consumed identities while anything is undecided.
        let ttl = self.limits.task_ttl_us;
        let scene = self.scene;
        let Self {
            tasks,
            reservations,
            ..
        } = self;
        for (task, ledger) in tasks.iter_mut() {
            if ledger.consumed.is_empty() || now.saturating_sub(ledger.last_active) <= ttl {
                continue;
            }
            let undecided = !ledger.quarantined.is_empty()
                || reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene);
            if !undecided {
                ledger.consumed.clear();
                ledger.order.clear();
                swept.tasks += 1;
            }
        }
        self.reap();
        swept
    }

    /// A lease disappeared without a device report.
    fn abandon(&mut self, stream: Stream) {
        let Some(i) = self.reservations.iter().position(|(s, _)| *s == stream) else {
            return;
        };
        let (_, r) = self.reservations.remove(i);
        let now = self.clock;
        self.time_out(r, now);
    }

    fn report(&mut self, stream: Stream, success: bool) {
        if let Some((_, r)) = self.reservations.iter_mut().find(|(s, _)| *s == stream) {
            r.state = ReservationState::Reported;
            r.device = Some(success);
        }
    }

    fn reserve(
        &mut self,
        task: TaskKey,
        stream: Stream,
        age: u64,
        now: u64,
        filter: Option<&MemberFilter>,
    ) -> Option<(Candidate, u64, u64, Scene)> {
        self.expire(now);
        self.observe(now)?;
        if now.checked_sub(self.captured)? > age {
            return None;
        }
        let scene = self.scene?;
        // Every in-flight reservation must still fit in the quarantine.
        let quarantined = self.tasks.get(&task).map_or(0, |l| l.quarantined.len());
        if quarantined + self.held(task) >= self.limits.quarantine_limit {
            return None;
        }
        let member = *self.snapshot.iter().find(|m| {
            m.visible
                && !self.blocked(task, m.id)
                && filter.is_none_or(|filter| {
                    filter(
                        Candidate {
                            id: m.id,
                            bounds: m.bounds,
                        },
                        self.version,
                    )
                })
        })?;
        if !self.touch(task, now) {
            return None;
        }
        self.reservations.push((
            stream,
            Reservation {
                task,
                member: member.id,
                scene,
                state: ReservationState::Reserved,
                device: None,
                expires: now.saturating_add(self.limits.lease_ttl_us),
            },
        ));
        Some((
            Candidate {
                id: member.id,
                bounds: member.bounds,
            },
            self.version,
            self.captured.saturating_add(age),
            scene,
        ))
    }

    /// The reserved member must still be visible where it was, in the same scene.
    fn current(&self, candidate: Candidate, scene: Scene) -> bool {
        self.scene == Some(scene)
            && self
                .snapshot
                .iter()
                .any(|m| m.id == candidate.id && m.visible && m.bounds == candidate.bounds)
    }

    fn settle(&mut self, stream: Stream, receipt: Receipt, now: u64) -> Disposition {
        let disposition = match self.reservations.iter().position(|(s, _)| *s == stream) {
            None => Disposition::Unknown,
            Some(i) => {
                // A receipt never revives a reservation whose lease already timed out.
                let expired = self.reservations[i].1.expires <= now;
                let (_, r) = self.reservations.remove(i);
                if expired {
                    self.time_out(r, now)
                } else {
                    self.decide(r, receipt, now)
                }
            }
        };
        self.expire(now);
        disposition
    }

    fn resolve(
        &mut self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> Disposition {
        self.expire(now);
        let Some(scene) = self.scene else {
            return Disposition::Unknown;
        };
        if !self
            .tasks
            .get_mut(&task)
            .is_some_and(|l| l.quarantined.remove(&member).is_some())
        {
            return Disposition::Unknown;
        }
        match resolution {
            Resolution::Consumed => {
                self.consume(task, member, scene, now);
                Disposition::Consumed
            }
            Resolution::Released => Disposition::Released,
        }
    }

    fn release(&mut self, task: TaskKey, now: u64) -> bool {
        self.expire(now);
        let Some(ledger) = self.tasks.get_mut(&task) else {
            return false;
        };
        let released = !ledger.consumed.is_empty() || !ledger.quarantined.is_empty();
        ledger.clear();
        self.reap();
        released
    }

    /// The host confirms the logical task succeeded. A key with an undecided
    /// member cannot be confirmed; release it explicitly instead.
    fn confirm(&mut self, task: TaskKey, now: u64) -> bool {
        self.expire(now);
        let undecided = self
            .tasks
            .get(&task)
            .is_some_and(|l| !l.quarantined.is_empty())
            || self.held(task) > 0;
        !undecided && self.release(task, now)
    }
}

pub struct TargetSet {
    region: Roi,
    age: u64,
    state: Arc<Mutex<State>>,
    dynamic: Option<Arc<DynamicShared>>,
}
/// The dynamic ledger and a counter that never needs the lock.
struct DynamicShared {
    state: Mutex<DynamicState>,
    /// Leases whose device report or drop could not be recorded because the
    /// ledger was busy. They stay unconfirmed and follow the timeout rule.
    unconfirmed: AtomicU64,
}
type MemberFilter = dyn Fn(Candidate, u64) -> bool + Send + Sync;

#[derive(Clone)]
pub struct AnyMatching {
    owner: Handle,
    age: u64,
    state: Weak<Mutex<State>>,
    dynamic: Option<DynamicBinding>,
    /// Optional per-grant restriction of the members this grant may reserve.
    /// It is evaluated against the observation version that supplies the
    /// member and again against the freshest observation before submit. It
    /// never creates or divides the task ledger.
    filter: Option<Arc<MemberFilter>>,
}
#[derive(Clone)]
struct DynamicBinding {
    ledger: Weak<DynamicShared>,
    task: Option<TaskKey>,
    stream: Option<Arc<Mutex<Option<Stream>>>>,
}
impl DynamicBinding {
    fn stream(&self) -> Option<Stream> {
        let cell = self.stream.as_ref()?;
        *cell.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TargetSet {
    pub fn new(region: Roi, max_age_us: u64) -> Self {
        Self {
            region,
            age: max_age_us,
            state: Arc::default(),
            dynamic: None,
        }
    }
    /// Dynamic set. Members are re-evaluated from `source` at every reservation.
    pub fn with_source(
        region: Roi,
        max_age_us: u64,
        source: impl CandidateSource + 'static,
        limits: LedgerLimits,
    ) -> Option<Self> {
        limits.valid().then(|| Self {
            region,
            age: max_age_us,
            state: Arc::default(),
            dynamic: Some(Arc::new(DynamicShared {
                state: Mutex::new(DynamicState {
                    source: Arc::new(source),
                    limits,
                    region,
                    age: max_age_us,
                    scene: None,
                    version: 0,
                    captured: 0,
                    snapshot: Vec::new(),
                    tasks: HashMap::new(),
                    reservations: Vec::new(),
                    clock: 0,
                }),
                unconfirmed: AtomicU64::new(0),
            })),
        })
    }
    /// Host only. Apply a new region/age to this dynamic set without replacing
    /// the Arc: the accepted observation, task ledgers (consumed, quarantined,
    /// in-flight) and reservations stay exactly as they were. The next
    /// reservation observes the source under the new bounds and age; the next
    /// submit revalidates under the same current policy. An observation with a
    /// member outside the new region is unsound and is refused by `observe`.
    pub(crate) fn reconfigure(&self, region: Roi, max_age_us: u64) -> bool {
        let Some(dynamic) = &self.dynamic else {
            return false;
        };
        let mut d = DynamicState::guard(&dynamic.state);
        d.region = region;
        d.age = max_age_us;
        true
    }
    /// Host only. All users of the same set arbitrate against one ledger.
    pub fn grant(&self, owner: Handle) -> AnyMatching {
        self.granted(owner, None)
    }
    /// Host only. A grant restricted to the members `filter` accepts at the
    /// observation version that is current when the member is chosen. All
    /// grants made by the same set still arbitrate in the same per-task
    /// ledger; changing a selector never creates a second ledger. The filter
    /// is checked again before submit against the freshest observation.
    pub fn grant_where(
        &self,
        owner: Handle,
        filter: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> AnyMatching {
        self.granted(owner, Some(Arc::new(filter)))
    }
    fn granted(&self, owner: Handle, filter: Option<Arc<MemberFilter>>) -> AnyMatching {
        AnyMatching {
            owner,
            // Published sets keep the age captured at grant time. Dynamic
            // reservations read `DynamicState::age` under the ledger lock so
            // reconfiguration applies to their next selection and submit.
            age: self.age,
            state: Arc::downgrade(&self.state),
            dynamic: self.dynamic.as_ref().map(|d| DynamicBinding {
                ledger: Arc::downgrade(d),
                task: None,
                stream: None,
            }),
            filter,
        }
    }
    /// Publish a full replacement in preference order. Version starts at 1.
    /// A malformed new snapshot invalidates the old one.
    pub fn publish(&self, version: u64, captured_us: u64, items: Vec<Candidate>) -> bool {
        if self.dynamic.is_some() {
            return false;
        }
        let mut keys = HashSet::new();
        let valid = items.len() <= 256
            && items
                .iter()
                .all(|c| self.region.contains(c.bounds) && keys.insert(c.id));
        let mut s = self.state.lock().unwrap();
        if version <= s.version {
            return false;
        }
        s.version = version;
        if !valid || captured_us < s.captured {
            s.items.clear();
            return false;
        }
        s.captured = captured_us;
        s.items = items;
        true
    }

    fn ledger(&self) -> Option<MutexGuard<'_, DynamicState>> {
        self.dynamic.as_ref().map(|d| DynamicState::guard(&d.state))
    }
    /// Re-evaluate the source now, outside a reservation. Call it on every
    /// scene or DOM change so a gap in presence is never missed.
    pub fn refresh(&self, now: u64) -> bool {
        let Some(mut d) = self.ledger() else {
            return false;
        };
        d.expire(now);
        d.observe(now).is_some()
    }
    /// Last accepted observation.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let d = self.ledger()?;
        Some(Snapshot {
            scene: d.scene?,
            version: d.version,
            captured_us: d.captured,
            members: d.snapshot.clone(),
        })
    }
    /// Host decision on a started effect. This is the only way a member is
    /// consumed, released or quarantined. A receipt for a reservation whose
    /// lease already timed out follows the timeout rule instead.
    pub fn receipt(&self, stream: Stream, receipt: Receipt, now: u64) -> Disposition {
        let Some(mut d) = self.ledger() else {
            return Disposition::Unknown;
        };
        d.settle(stream, receipt, now)
    }
    /// Host decision on a quarantined member.
    pub fn resolve_quarantine(
        &self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> Disposition {
        let Some(mut d) = self.ledger() else {
            return Disposition::Unknown;
        };
        d.resolve(task, member, resolution, now)
    }
    /// Explicit release of a task key: consumed and quarantined members are dropped.
    pub fn release_task(&self, task: TaskKey, now: u64) -> bool {
        self.ledger().is_some_and(|mut d| d.release(task, now))
    }
    /// The host confirms the logical task succeeded, which releases its key.
    /// Fails while the key has an in-flight or quarantined member, and when the
    /// key holds nothing to release.
    pub fn confirm_task(&self, task: TaskKey, now: u64) -> bool {
        self.ledger().is_some_and(|mut d| d.confirm(task, now))
    }
    /// Time out reservations and idle task keys.
    pub fn sweep(&self, now: u64) -> Swept {
        self.ledger()
            .map_or_else(Swept::default, |mut d| d.expire(now))
    }
    pub fn ledger_stats(&self, task: TaskKey) -> LedgerStats {
        let Some(d) = self.ledger() else {
            return LedgerStats::default();
        };
        let Some(ledger) = d.tasks.get(&task) else {
            return LedgerStats::default();
        };
        LedgerStats {
            consumed: ledger.consumed.len(),
            quarantined: ledger.quarantined.len(),
            held: d.held(task),
            last_active_us: Some(ledger.last_active),
        }
    }
    pub fn reservation(&self, stream: Stream) -> Option<ReservationInfo> {
        let d = self.ledger()?;
        let (_, r) = d.reservations.iter().find(|(s, _)| *s == stream)?;
        Some(ReservationInfo {
            task: r.task,
            member: r.member,
            scene: r.scene,
            state: r.state,
            device_reported: r.device,
            expires_us: r.expires,
        })
    }
    /// Quarantined members of a task key, oldest first. Read-only: disposing of
    /// one is `resolve_quarantine`.
    pub fn quarantined(&self, task: TaskKey) -> Vec<QuarantinedMember> {
        let Some(d) = self.ledger() else {
            return Vec::new();
        };
        let mut members: Vec<QuarantinedMember> = d
            .tasks
            .get(&task)
            .map_or_else(Vec::new, |l| l.quarantined.values().copied().collect());
        members.sort_by_key(|m| (m.since_us, m.id.namespace, m.id.object, m.id.generation));
        members
    }
    /// Leases whose device report or drop could not be recorded because the
    /// ledger was busy. They stay unconfirmed and follow the timeout rule.
    pub fn unconfirmed_leases(&self) -> u64 {
        self.dynamic
            .as_ref()
            .map_or(0, |d| d.unconfirmed.load(Ordering::Relaxed))
    }
}

type Check = dyn Fn(Candidate, u64) -> bool + Send + Sync;
pub(crate) struct Request {
    grant: AnyMatching,
    check: Box<Check>,
}
impl AnyMatching {
    pub(crate) fn request(
        &self,
        owner: Handle,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Option<Request> {
        if self.owner != owner {
            return None;
        }
        // A dynamic grant carries no task key until `program_any_click_dynamic`
        // scopes it to one.
        let live = match &self.dynamic {
            Some(binding) => binding.task.is_some() && binding.ledger.strong_count() > 0,
            None => self.state.strong_count() > 0,
        };
        live.then(|| Request {
            grant: self.clone(),
            check: Box::new(check),
        })
    }
    fn scoped(&self, task: TaskKey) -> Option<Self> {
        let binding = self.dynamic.as_ref()?;
        Some(Self {
            owner: self.owner,
            age: self.age,
            state: Weak::new(),
            dynamic: Some(DynamicBinding {
                ledger: binding.ledger.clone(),
                task: Some(task),
                stream: Some(Arc::new(Mutex::new(None))),
            }),
            filter: self.filter.clone(),
        })
    }
    fn bind(&self, stream: Stream) {
        if let Some(cell) = self.dynamic.as_ref().and_then(|b| b.stream.as_ref()) {
            *cell.lock().unwrap_or_else(PoisonError::into_inner) = Some(stream);
        }
    }
}

struct DynamicLease {
    ledger: Weak<DynamicShared>,
    stream: Stream,
    scene: Scene,
    reported: bool,
}

pub(crate) struct Lease {
    state: Weak<Mutex<State>>,
    dynamic: Option<DynamicLease>,
    pub candidate: Candidate,
    version: u64,
    until: u64,
    consumed: bool,
}
impl Request {
    pub(crate) fn reserve(&self, now: u64) -> Option<Lease> {
        let Some(binding) = &self.grant.dynamic else {
            return self.reserve_published(now);
        };
        let shared = binding.ledger.upgrade()?;
        let mut d = DynamicState::try_guard(&shared.state)?;
        let age = d.age;
        let (candidate, version, until, scene) = d.reserve(
            binding.task?,
            binding.stream()?,
            age,
            now,
            self.grant.filter.as_deref(),
        )?;
        Some(Lease {
            state: Weak::new(),
            dynamic: Some(DynamicLease {
                ledger: binding.ledger.clone(),
                stream: binding.stream()?,
                scene,
                reported: false,
            }),
            candidate,
            version,
            until,
            consumed: false,
        })
    }
    fn reserve_published(&self, now: u64) -> Option<Lease> {
        let shared = self.grant.state.upgrade()?;
        let mut s = shared.try_lock().ok()?;
        if now.checked_sub(s.captured)? > self.grant.age {
            return None;
        }
        let filter = self.grant.filter.as_deref();
        let candidate = *s
            .items
            .iter()
            .find(|c| !s.taken.contains(&c.id) && filter.is_none_or(|f| f(**c, s.version)))?;
        if s.taken.len() >= TAKEN_LIMIT && !s.recycle() {
            return None;
        }
        s.taken.insert(candidate.id);
        s.leased.insert(candidate.id);
        s.order.push_back(candidate.id);
        if s.order.len() > 2 * TAKEN_LIMIT {
            s.compact();
        }
        Some(Lease {
            state: self.grant.state.clone(),
            dynamic: None,
            candidate,
            version: s.version,
            until: s.captured.saturating_add(self.grant.age),
            consumed: false,
        })
    }
    pub(crate) fn submit(
        &self,
        lease: &Lease,
        now: u64,
        start: impl FnOnce(u64) -> bool,
    ) -> Option<bool> {
        if now > lease.until {
            return None;
        }
        if !(self.check)(lease.candidate, lease.version) {
            return None;
        }
        let Some(dynamic) = &lease.dynamic else {
            return self.submit_published(lease, start);
        };
        let shared = dynamic.ledger.upgrade()?;
        let mut d = DynamicState::try_guard(&shared.state)?;
        // Final validation against the freshest observation, serialized with the
        // nonblocking device start.
        d.observe(now)?;
        if !d.current(lease.candidate, dynamic.scene) {
            return None;
        }
        // The selector that admitted the member is checked again against the
        // freshest observation. Metadata and membership come from that same
        // version; a refreshed label cannot keep an old match alive.
        if self
            .grant
            .filter
            .as_deref()
            .is_some_and(|filter| !filter(lease.candidate, d.version))
        {
            return None;
        }
        let until = d.captured.saturating_add(d.age);
        let reservation = d
            .reservations
            .iter_mut()
            .find(|(s, _)| *s == dynamic.stream)
            // A lease that timed out before the device start is never started.
            .filter(|(_, r)| r.state == ReservationState::Reserved && now < r.expires)?;
        let accepted = start(until);
        if accepted {
            reservation.1.state = ReservationState::Started;
        }
        Some(accepted)
    }
    fn submit_published(&self, lease: &Lease, start: impl FnOnce(u64) -> bool) -> Option<bool> {
        let shared = lease.state.upgrade()?;
        let s = shared.try_lock().ok()?;
        if s.version != lease.version {
            return None;
        }
        if self
            .grant
            .filter
            .as_deref()
            .is_some_and(|filter| !filter(lease.candidate, s.version))
        {
            return None;
        }
        // Serialize final validation and the nonblocking device start.
        Some(start(lease.until))
    }
}
impl Lease {
    pub(crate) fn finish(mut self, success: bool) {
        self.consumed = success;
        if let Some(dynamic) = &mut self.dynamic {
            // The device reported. Nothing is consumed or released here: the
            // host decides with `TargetSet::receipt`. This path never waits for
            // the ledger: a busy ledger leaves the reservation unconfirmed.
            dynamic.reported = true;
            if let Some(shared) = dynamic.ledger.upgrade() {
                match DynamicState::try_guard(&shared.state) {
                    Some(mut d) => d.report(dynamic.stream, success),
                    None => {
                        shared.unconfirmed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(shared) = self.state.upgrade() {
            let mut s = shared.lock().unwrap();
            s.leased.remove(&self.candidate.id);
            if !self.consumed {
                s.taken.remove(&self.candidate.id);
            }
        }
        if let Some(dynamic) = &self.dynamic
            && !dynamic.reported
            && let Some(shared) = dynamic.ledger.upgrade()
        {
            // Never started: released. Started without a device report: the
            // effect may have happened, so the member is quarantined. A busy
            // ledger is not waited for: the reservation follows the timeout rule.
            match DynamicState::try_guard(&shared.state) {
                Some(mut d) => d.abandon(dynamic.stream),
                None => {
                    shared.unconfirmed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

impl Kernel {
    /// Dynamic any-click. Preconditions, late binding and final validation are
    /// the ones of [`Kernel::program_any_click`]. The member is re-evaluated
    /// from the source when the pointer is reserved, deduplicated by `task`
    /// with every other trigger and round, and consumed only by
    /// [`TargetSet::receipt`].
    pub fn program_any_click_dynamic(
        &mut self,
        turn: Turn,
        grant: &AnyMatching,
        task: TaskKey,
        now: u64,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        self.program_any_click_dynamic_leased(turn, grant, task, now, Vec::new(), check)
    }

    /// Dynamic any-click with explicit extra resource classes from the selector
    /// effect. The same ledger, preconditions and late binding apply; the
    /// classes ride the final local click to the resource scheduler.
    pub fn program_any_click_dynamic_leased(
        &mut self,
        turn: Turn,
        grant: &AnyMatching,
        task: TaskKey,
        now: u64,
        extra_resources: Vec<crate::host::intent::Resource>,
        check: impl Fn(Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        let Some(scoped) = grant.scoped(task) else {
            return Err(turn);
        };
        let stream = self.program_any_click_leased(turn, &scoped, now, extra_resources, check)?;
        scoped.bind(stream);
        Ok(stream)
    }
}
