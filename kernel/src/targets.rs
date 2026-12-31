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
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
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
/// Bounded queue of quarantine transitions waiting for the host observer.
/// Host drains after every lifecycle operation; the cap protects direct library
/// users that never install an observer from unbounded memory growth.
const QUARANTINE_NOTICE_LIMIT: usize = 65_536;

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

impl Resolution {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Resolution::Consumed => "consumed",
            Resolution::Released => "released",
        }
    }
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

impl QuarantineReason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            QuarantineReason::Uncertain => "uncertain",
            QuarantineReason::SuccessWithoutDeviceSuccess => "success_without_device_success",
            QuarantineReason::NoDeviceReport => "no_device_report",
            QuarantineReason::Unconfirmed => "unconfirmed",
        }
    }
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
    /// Reservations in flight for this key in the current active scene. Kept
    /// scene-scoped for reserve capacity and core stats compatibility; operator
    /// gates and the operator HTTP `stats.held` count cover every scene instead
    /// (`Host::any_task_in_flight`).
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

/// What an atomic host-side release of an idle task key did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdleRelease {
    /// The key was released; these consumed/quarantined entries were dropped.
    Released {
        consumed: usize,
        quarantined: usize,
    },
    /// A reservation for the key is still live. Nothing was changed.
    InFlight,
    /// There is no active set or the key holds nothing to release.
    Empty,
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
    // Identities whose consumed/quarantined entry was restored from a checkpoint.
    // They are recovered fences: scene switches, observation gaps, idle TTL,
    // eviction and ordinary reservations never remove them. Only an explicit
    // confirm/release or a quarantine resolution changes them; a Consumed
    // resolution keeps the resulting consumed entry recovered.
    recovered_consumed: HashSet<Identity>,
    recovered_quarantined: HashSet<Identity>,
    created: u64,
    last_active: u64,
}
impl TaskLedger {
    /// An identity that reappeared after a gap is a different member. A
    /// recovered consumed fence is never forgotten by this observation rule.
    fn forget(&mut self, id: &Identity) {
        if self.recovered_consumed.contains(id) {
            return;
        }
        if self.consumed.remove(id) {
            self.order.retain(|c| c != id);
        }
    }
    fn consume(&mut self, id: Identity, limit: usize, recovered: bool) -> bool {
        if self.consumed.contains(&id) {
            if recovered {
                self.recovered_consumed.insert(id);
            }
            return true;
        }
        if self.consumed.len() >= limit {
            // Recycle ordinary entries first so restored fences survive capacity
            // pressure. If every consumed entry is a recovered fence, only an
            // explicit operator resolution (recovered = true) may recycle the
            // oldest recovered identity; ordinary new work is refused admission
            // by `reserve` while full, so a recovered guard is never dropped
            // without an operator decision.
            let victim = self
                .order
                .iter()
                .copied()
                .find(|old| !self.recovered_consumed.contains(old));
            let victim = match victim {
                Some(oldest) => Some(oldest),
                None if recovered => self.order.front().copied(),
                None => None,
            };
            if let Some(oldest) = victim {
                self.order.retain(|c| *c != oldest);
                self.consumed.remove(&oldest);
                self.recovered_consumed.remove(&oldest);
            } else {
                // Ordinary consumption never evicts a recovered fence, and an
                // empty order log cannot make room. Do not record past the
                // bounded limit; `reserve` already refuses this ordinary path.
                return false;
            }
        }
        self.consumed.insert(id);
        if recovered {
            self.recovered_consumed.insert(id);
        }
        self.order.push_back(id);
        true
    }
    fn clear(&mut self) {
        self.consumed.clear();
        self.order.clear();
        self.quarantined.clear();
        self.recovered_consumed.clear();
        self.recovered_quarantined.clear();
    }
    fn is_empty(&self) -> bool {
        self.consumed.is_empty() && self.quarantined.is_empty()
    }
    fn has_recovered_fence(&self) -> bool {
        !self.recovered_consumed.is_empty() || !self.recovered_quarantined.is_empty()
    }
    /// A scene switch clears ordinary runtime entries but keeps every recovered
    /// fence in place. `order` stays oldest-first.
    fn drop_ordinary_for_scene(&mut self) {
        let recovered_consumed = std::mem::take(&mut self.recovered_consumed);
        self.consumed.retain(|id| recovered_consumed.contains(id));
        let consumed = &self.consumed;
        self.order.retain(|id| consumed.contains(id));
        self.recovered_consumed = recovered_consumed;
        let recovered_quarantined = std::mem::take(&mut self.recovered_quarantined);
        self.quarantined.retain(|id, _| recovered_quarantined.contains(id));
        self.recovered_quarantined = recovered_quarantined;
    }
    /// Idle TTL reclaims only ordinary consumed entries. Recovered consumed
    /// fences and every quarantine entry stay until an explicit disposition.
    fn drop_ordinary_consumed(&mut self) -> bool {
        let before = self.consumed.len();
        let recovered = std::mem::take(&mut self.recovered_consumed);
        self.consumed.retain(|id| recovered.contains(id));
        let consumed = &self.consumed;
        self.order.retain(|id| consumed.contains(id));
        self.recovered_consumed = recovered;
        self.consumed.len() < before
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
    // Incremental quarantine transitions since the host last drained them.
    // Every expiry/receipt/operator operation runs under this same lock, so the
    // host never needs a before/after scan of all quarantined members.
    quarantine_notices: VecDeque<(TaskKey, QuarantinedMember)>,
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
    /// Reservations for this task in every scene, including old-scene leases
    /// retained until receipt or timeout after a scene switch/seal. Operator
    /// disposition gates use this count; reserve capacity and `held` stay
    /// current-scene. Callers apply expiry first when they need a live gate.
    fn held_any(&self, task: TaskKey) -> usize {
        self.reservations
            .iter()
            .filter(|(_, r)| r.task == task)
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
        if obs.members.len() > MEMBER_LIMIT {
            return false;
        }
        if obs.members.len() <= 24 {
            return obs.members.iter().enumerate().all(|(i, m)| {
                m.id.namespace == obs.scene.namespace
                    && self.region.contains(m.bounds)
                    && !obs.members[..i].iter().any(|prev| prev.id == m.id)
            });
        }
        let mut keys = HashSet::with_capacity(obs.members.len());
        obs.members.iter().all(|m| {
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
            // and block nothing in the new one. The accepted switch also voids
            // pending notifications from the old task ledgers just cleared here:
            // `refresh` may have queued an old-scene timeout earlier in this same
            // call, and broadcasting it after the clear would name a quarantine
            // that no read can find.
            self.scene = Some(obs.scene);
            self.snapshot.clear();
            // Ordinary runtime ledgers belong to the previous scene. Recovered
            // checkpoint fences are sticky and survive this scene reset until
            // an operator explicitly disposes of them.
            for ledger in self.tasks.values_mut() {
                ledger.drop_ordinary_for_scene();
            }
            self.tasks.retain(|_, ledger| !ledger.is_empty());
            self.quarantine_notices.clear();
        }
        // An object number that comes back after a gap without a new generation
        // is a different member: it inherits no consumed state. Quarantined and
        // in-flight identities keep blocking until the host decides.
        if !self.tasks.is_empty() && !obs.members.is_empty() {
            let previous_set = (self.snapshot.len() > 24 && obs.members.len() > 8)
                .then(|| self.snapshot.iter().map(|m| m.id).collect::<HashSet<Identity>>());
            for m in &obs.members {
                let appeared = match &previous_set {
                    Some(prev) => !prev.contains(&m.id),
                    None => !self.snapshot.iter().any(|old| old.id == m.id),
                };
                if appeared {
                    for ledger in self.tasks.values_mut() {
                        ledger.forget(&m.id);
                    }
                }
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
                !ledger.has_recovered_fence()
                    && ledger.quarantined.is_empty()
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
        let entry = QuarantinedMember {
            id: member,
            since_us: now,
            reason,
        };
        let changed = {
            let ledger = self.tasks.entry(task).or_default();
            let previous = ledger.quarantined.insert(member, entry);
            previous != Some(entry)
        };
        if changed {
            if self.quarantine_notices.len() >= QUARANTINE_NOTICE_LIMIT {
                self.quarantine_notices.pop_front();
            }
            self.quarantine_notices.push_back((task, entry));
        }
    }

    fn record_consumed(&mut self, task: TaskKey, member: Identity, recovered: bool, now: u64) -> bool {
        let limit = self.limits.consumed_limit;
        let ledger = self.tasks.entry(task).or_default();
        let recorded = ledger.consume(member, limit, recovered);
        ledger.last_active = now;
        recorded
    }
    fn consume(&mut self, task: TaskKey, member: Identity, scene: Scene, now: u64) {
        if Some(scene) != self.scene {
            return;
        }
        let _ = self.record_consumed(task, member, false, now);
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

    /// Host-only atomic scene close. The dynamic identity is `(namespace,
    /// epoch)`; when the Host learns the epoch changed it must not keep judging
    /// old-scene reservations against the old `scene` while the candidate
    /// source is temporarily `None`. Clearing the active scene/snapshot/tasks
    /// makes every old reservation stale (at timeout or receipt), never a
    /// current-scene quarantine. Version/capture watermarks stay monotonic.
    fn seal_scene(&mut self, now: u64) -> Swept {
        self.clock = self.clock.max(now);
        self.scene = None;
        self.snapshot.clear();
        // Sealing discards ordinary task ledgers of the old scene. Recovered
        // checkpoint fences are not scene-scoped and remain until an operator
        // confirms/releases or resolves each quarantined member.
        for ledger in self.tasks.values_mut() {
            ledger.drop_ordinary_for_scene();
        }
        self.tasks.retain(|_, ledger| !ledger.is_empty());
        // Notices still queued for the tasks just discarded are void too. A
        // Host that observed a real epoch switch must not later publish an old
        // quarantine that its own sealed ledger can no longer show.
        self.quarantine_notices.clear();
        self.expire(now)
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
            // Recovered consumed fences never idle-expire. Ordinary consumed
            // entries still follow the configured TTL when nothing is undecided.
            if ledger.consumed.len() == ledger.recovered_consumed.len()
                || now.saturating_sub(ledger.last_active) <= ttl
            {
                continue;
            }
            let undecided = !ledger.quarantined.is_empty()
                || reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene);
            if !undecided && ledger.drop_ordinary_consumed() {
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
        // Recovered consumed fences are not recycled by ordinary new work. If
        // every consumed entry for this key is recovered and the consumed limit
        // is full, refuse admission until an operator confirms/releases (or an
        // explicit Consumed resolution frees capacity). Existing capacity is
        // never exceeded and a guard is never silently dropped.
        if let Some(ledger) = self.tasks.get(&task)
            && !ledger.recovered_consumed.is_empty()
            && ledger.consumed.len() == ledger.recovered_consumed.len()
            && ledger.consumed.len() >= self.limits.consumed_limit
        {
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
    ) -> (Disposition, Option<QuarantinedMember>) {
        // Expiry is always first. A lease that has reached its deadline is
        // quarantined (and queued for observation) before the operator removes
        // or reclassifies that entry, so the returned prior is complete and
        // release/resolve cannot swallow the timeout transition.
        self.expire(now);
        // A recovered quarantine fence has no current-scene dependency: the
        // operator may resolve it before the first new observation, after a
        // scene switch, or while no scene is active at all. Non-recovered
        // runtime quarantine entries were already cleared by scene seal/switch.
        let Some(ledger) = self.tasks.get_mut(&task) else {
            return (Disposition::Unknown, None);
        };
        let Some(previous) = ledger.quarantined.remove(&member) else {
            return (Disposition::Unknown, None);
        };
        let recovered = ledger.recovered_quarantined.remove(&member);
        let disposition = match resolution {
            Resolution::Consumed => {
                // A recovered quarantine resolved as Consumed stays a recovered
                // consumed fence: later scene resets and idle TTL do not erase
                // the operator's decision.
                let _ = self.record_consumed(task, member, recovered, now);
                Disposition::Consumed
            }
            Resolution::Released => Disposition::Released,
        };
        // Removing the last undecided member can make an old consumed set idle
        // retroactively. Re-apply the same TTL/reap rules at this instant so
        // stats and next_deadline_us never leave an already-due ledger behind.
        self.expire(now);
        (disposition, Some(previous))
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

    /// Release only when no live reservation for this key remains in any scene
    /// (old-scene reservations are still live until receipt or timeout).
    /// Checking and dropping happen under the one ledger lock, so a late
    /// in-flight effect cannot race a key release and begin sharing that key
    /// with a new task.
    fn release_if_idle(&mut self, task: TaskKey, now: u64) -> IdleRelease {
        self.expire(now);
        if self.held_any(task) > 0 {
            return IdleRelease::InFlight;
        }
        let Some(ledger) = self.tasks.get(&task) else {
            return IdleRelease::Empty;
        };
        let consumed = ledger.consumed.len();
        let quarantined = ledger.quarantined.len();
        if consumed == 0 && quarantined == 0 {
            return IdleRelease::Empty;
        }
        self.release(task, now);
        IdleRelease::Released {
            consumed,
            quarantined,
        }
    }

    /// The host confirms the logical task succeeded. A key with an undecided
    /// member or any live reservation in any scene cannot be confirmed; release
    /// it explicitly instead.
    fn confirm(&mut self, task: TaskKey, now: u64) -> bool {
        self.expire(now);
        let undecided = self
            .tasks
            .get(&task)
            .is_some_and(|l| !l.quarantined.is_empty())
            || self.held_any(task) > 0;
        !undecided && self.release(task, now)
    }
}

fn identity_from_checkpoint(id: crate::checkpoint::AnyFenceIdentity) -> Identity {
    Identity {
        namespace: id[0],
        object: id[1],
        generation: id[2],
    }
}

fn reason_from_checkpoint(reason: crate::checkpoint::AnyFenceReasonCheckpoint) -> QuarantineReason {
    use crate::checkpoint::AnyFenceReasonCheckpoint as Reason;
    match reason {
        Reason::Uncertain => QuarantineReason::Uncertain,
        Reason::SuccessWithoutDeviceSuccess => QuarantineReason::SuccessWithoutDeviceSuccess,
        Reason::NoDeviceReport => QuarantineReason::NoDeviceReport,
        Reason::Unconfirmed => QuarantineReason::Unconfirmed,
    }
}

fn reason_to_checkpoint(reason: QuarantineReason) -> crate::checkpoint::AnyFenceReasonCheckpoint {
    use crate::checkpoint::AnyFenceReasonCheckpoint as Reason;
    match reason {
        QuarantineReason::Uncertain => Reason::Uncertain,
        QuarantineReason::SuccessWithoutDeviceSuccess => Reason::SuccessWithoutDeviceSuccess,
        QuarantineReason::NoDeviceReport => Reason::NoDeviceReport,
        QuarantineReason::Unconfirmed => Reason::Unconfirmed,
    }
}

/// Full coordinate range used only while a restored dynamic ledger has no
/// scene viewport yet. A fresh restored Host has no observation to select from;
/// its first scene sync reconfigures the real viewport/age in place.
pub(crate) fn unrestricted_region() -> Roi {
    Roi::new(i32::MIN, i32::MIN, u32::MAX, u32::MAX)
        .expect("the full coordinate range is a nonempty region")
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
                    quarantine_notices: VecDeque::new(),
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
        let valid = items.len() <= MEMBER_LIMIT
            && if items.len() <= 24 {
                items.iter().enumerate().all(|(i, c)| {
                    self.region.contains(c.bounds) && !items[..i].iter().any(|prev| prev.id == c.id)
                })
            } else {
                let mut keys = HashSet::with_capacity(items.len());
                items
                    .iter()
                    .all(|c| self.region.contains(c.bounds) && keys.insert(c.id))
            };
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
        d.resolve(task, member, resolution, now).0
    }
    /// Host-only resolution that also returns the exact removed quarantine
    /// entry (reason and entry time included), even when this very call first
    /// observed the lease expiry. The corresponding notice is already queued.
    pub(crate) fn resolve_quarantine_host(
        &self,
        task: TaskKey,
        member: Identity,
        resolution: Resolution,
        now: u64,
    ) -> (Disposition, Option<QuarantinedMember>) {
        let Some(mut d) = self.ledger() else {
            return (Disposition::Unknown, None);
        };
        d.resolve(task, member, resolution, now)
    }
    /// Host-only: atomically close the active dynamic scene when the Host knows
    /// the epoch changed. Old in-flight reservations remain recorded and become
    /// stale on timeout/receipt; old snapshots/tasks do not survive the switch.
    pub(crate) fn seal_scene(&self, now: u64) -> Swept {
        self.ledger()
            .map_or_else(Swept::default, |mut d| d.seal_scene(now))
    }
    /// Drain only new quarantine transitions queued under the ledger lock.
    /// Cost is proportional to new entries, never to the resident quarantine.
    pub(crate) fn take_quarantine_notices(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        let Some(mut d) = self.ledger() else {
            return Vec::new();
        };
        d.quarantine_notices.drain(..).collect()
    }
    #[cfg(test)]
    /// Unit-test fixture only: enter one new quarantine through the same
    /// task-limit gate and queue transition as a real receipt/timeout. It never
    /// bypasses task or per-task quarantine capacity.
    pub(crate) fn seed_quarantine_for_test(
        &self,
        task: TaskKey,
        member: Identity,
        scene: Scene,
        now: u64,
    ) -> bool {
        let Some(mut d) = self.ledger() else {
            return false;
        };
        if let Some(active) = d.scene {
            if active != scene {
                return false;
            }
        } else {
            d.scene = Some(scene);
        }
        let before = d.tasks.get(&task).map_or(0, |ledger| ledger.quarantined.len());
        if before >= d.limits.quarantine_limit || !d.touch(task, now) {
            return false;
        }
        d.quarantine(task, member, scene, QuarantineReason::Uncertain, now);
        d.tasks
            .get(&task)
            .is_some_and(|ledger| ledger.quarantined.len() == before + 1)
    }
    /// Explicit release of a task key: consumed and quarantined members are dropped.
    pub fn release_task(&self, task: TaskKey, now: u64) -> bool {
        self.ledger().is_some_and(|mut d| d.release(task, now))
    }
    /// Host-only atomic variant of `release_task`: refuses while this key still
    /// has a live reservation, so an effect that may yet land can never share a
    /// key with a newly released/reselected task. Timeouts are applied first
    /// under the same lock. Returns the counts the release actually dropped.
    pub(crate) fn release_task_if_idle(&self, task: TaskKey, now: u64) -> IdleRelease {
        self.ledger().map_or(IdleRelease::Empty, |mut d| d.release_if_idle(task, now))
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
    /// Earliest future host instant at which `sweep` changes this ledger: a live
    /// reservation lease expires, or an idle task key's consumed identities are
    /// reclaimed. A quarantined member never expires, so it contributes no wake.
    pub fn next_deadline_us(&self, now: u64) -> Option<u64> {
        let d = self.ledger()?;
        let mut next = None;
        let mut offer = |at: u64| {
            if at > now {
                next = Some(next.map_or(at, |current: u64| current.min(at)));
            }
        };
        for (_, reservation) in &d.reservations {
            offer(reservation.expires);
        }
        let ttl = d.limits.task_ttl_us;
        let scene = d.scene;
        for (task, ledger) in &d.tasks {
            // Recovered consumed fences never idle-expire, so a task holding
            // only recovered consumed entries must not offer a TTL wake.
            if ledger.consumed.len() == ledger.recovered_consumed.len() {
                continue;
            }
            let undecided = !ledger.quarantined.is_empty()
                || d.reservations
                    .iter()
                    .any(|(_, r)| r.task == *task && Some(r.scene) == scene);
            if !undecided
                && let Some(due) = ledger
                    .last_active
                    .checked_add(ttl)
                    .and_then(|at| at.checked_add(1))
            {
                offer(due);
            }
        }
        next
    }
    /// All quarantined members with their task keys, sorted deterministically.
    /// Host-only observer input for lifecycle events; still read-only.
    pub(crate) fn quarantine_entries(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        let Some(d) = self.ledger() else {
            return Vec::new();
        };
        let mut entries: Vec<(TaskKey, QuarantinedMember)> = d
            .tasks
            .iter()
            .flat_map(|(task, ledger)| {
                ledger
                    .quarantined
                    .values()
                    .copied()
                    .map(move |member| (*task, member))
            })
            .collect();
        entries.sort_by_key(|(task, member)| {
            (
                task.scope,
                task.id,
                member.since_us,
                member.id.namespace,
                member.id.object,
                member.id.generation,
            )
        });
        entries
    }
    /// Recorded live reservations for `task` across every scene, including
    /// old-scene leases retained after a scene switch/seal. This is the count
    /// used by operator confirm/release gates and the operator HTTP stats view;
    /// `ledger_stats(task).held` intentionally remains current-scene only.
    /// Read-only: callers that need a live gate apply expiry under the lock
    /// first via the mutating operator paths.
    pub(crate) fn held_any(&self, task: TaskKey) -> usize {
        self.ledger()
            .map_or(0, |d| d.held_any(task))
    }

    /// Whether `member` is already consumed, quarantined or reserved for `task`.
    pub(crate) fn is_blocked(&self, task: TaskKey, member: Identity) -> bool {
        self.ledger().is_some_and(|d| d.blocked(task, member))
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

    /// Export the bounded, deterministic fence snapshot for this dynamic
    /// AnyMatching ledger. Returns `None` for a published (non-dynamic) set or
    /// when the ledger holds no fence entries or pending leases. State that
    /// cannot fit the versioned format bounds is an error: a checkpoint must
    /// never silently drop or truncate Any guards.
    pub fn checkpoint_export(
        &self,
        captured_us: u64,
    ) -> Result<Option<crate::checkpoint::AnyFenceCheckpoint>, String> {
        let Some(dynamic) = &self.dynamic else {
            return Ok(None);
        };
        let d = DynamicState::guard(&dynamic.state);
        let mut tasks: Vec<crate::checkpoint::AnyFenceTaskCheckpoint> = Vec::new();
        for (task, ledger) in &d.tasks {
            if ledger.is_empty() {
                continue;
            }
            let mut consumed: Vec<crate::checkpoint::AnyFenceIdentity> =
                Vec::with_capacity(ledger.consumed.len());
            let mut seen: HashSet<Identity> = HashSet::new();
            for id in &ledger.order {
                if ledger.consumed.contains(id) && seen.insert(*id) {
                    consumed.push([id.namespace, id.object, id.generation]);
                }
            }
            if consumed.len() != ledger.consumed.len() {
                // Defensive: keep the oldest-first order above, then include any
                // consumed identity that the order log missed, deterministically.
                let mut missing: Vec<Identity> = ledger
                    .consumed
                    .iter()
                    .copied()
                    .filter(|id| !seen.contains(id))
                    .collect();
                missing.sort_by_key(|id| (id.namespace, id.object, id.generation));
                consumed.extend(
                    missing
                        .into_iter()
                        .map(|id| [id.namespace, id.object, id.generation]),
                );
            }
            let mut quarantined: Vec<crate::checkpoint::AnyFenceQuarantineCheckpoint> = ledger
                .quarantined
                .values()
                .map(|member| crate::checkpoint::AnyFenceQuarantineCheckpoint {
                    member: [member.id.namespace, member.id.object, member.id.generation],
                    reason: reason_to_checkpoint(member.reason),
                    since_us: member.since_us,
                })
                .collect();
            quarantined.sort_by_key(|entry| {
                (
                    entry.since_us,
                    entry.member[0],
                    entry.member[1],
                    entry.member[2],
                )
            });
            tasks.push(crate::checkpoint::AnyFenceTaskCheckpoint {
                task: [task.scope, task.id],
                consumed,
                quarantined,
                last_active_us: ledger.last_active,
            });
        }
        tasks.sort_by_key(|entry| (entry.task[0], entry.task[1]));
        // A member can be held in more than one scene before its old lease
        // settles. The recovery fence is per (task, member): coalesce those into
        // one pending entry so restore cannot count the same guard twice.
        let mut pending: BTreeMap<([u64; 2], [u64; 3]), u64> = BTreeMap::new();
        for (_, reservation) in &d.reservations {
            let key = (
                [reservation.task.scope, reservation.task.id],
                [
                    reservation.member.namespace,
                    reservation.member.object,
                    reservation.member.generation,
                ],
            );
            pending
                .entry(key)
                .and_modify(|expires_us| *expires_us = (*expires_us).max(reservation.expires))
                .or_insert(reservation.expires);
        }
        let pending: Vec<crate::checkpoint::AnyFencePendingCheckpoint> = pending
            .into_iter()
            .map(|((task, member), expires_us)| crate::checkpoint::AnyFencePendingCheckpoint {
                task,
                member,
                expires_us,
            })
            .collect();
        if tasks.is_empty() && pending.is_empty() {
            return Ok(None);
        }
        let snapshot = crate::checkpoint::AnyFenceCheckpoint {
            version: crate::checkpoint::ANY_FENCE_CHECKPOINT_VERSION,
            captured_us,
            tasks,
            pending,
        };
        snapshot
            .validate()
            .map_err(|error| format!("AnyMatching checkpoint fence cannot be exported: {error}"))?;
        Ok(Some(snapshot))
    }

    /// Restore a validated checkpoint fence snapshot into a fresh dynamic set.
    /// Every consumed/quarantine entry becomes a recovered fence; every pending
    /// lease becomes `QuarantineReason::Uncertain` at `captured_us` (no lease is
    /// recreated, re-reserved or replayed). Counts are checked against the live
    /// `LedgerLimits` before anything is inserted, so over-limit state is
    /// rejected rather than trimmed.
    pub fn checkpoint_restore(
        &self,
        snapshot: &crate::checkpoint::AnyFenceCheckpoint,
    ) -> Result<(), String> {
        snapshot.validate()?;
        let Some(dynamic) = &self.dynamic else {
            return Err("published target sets do not carry an AnyMatching task ledger".to_owned());
        };
        let mut d = DynamicState::guard(&dynamic.state);
        if d.scene.is_some()
            || d.version != 0
            || d.captured != 0
            || !d.snapshot.is_empty()
            || !d.tasks.is_empty()
            || !d.reservations.is_empty()
            || !d.quarantine_notices.is_empty()
        {
            return Err(
                "AnyMatching recovery fences can only be restored into a fresh dynamic set"
                    .to_owned(),
            );
        }
        // Validate against the live limits before mutating. `validate` already
        // checked the versioned format bounds; a smaller live ledger must reject
        // rather than drop guards.
        let mut task_keys: BTreeSet<[u64; 2]> = BTreeSet::new();
        let mut quarantine_by_task: BTreeMap<[u64; 2], BTreeSet<[u64; 3]>> = BTreeMap::new();
        for task in &snapshot.tasks {
            task_keys.insert(task.task);
            if task.consumed.len() > d.limits.consumed_limit {
                return Err(format!(
                    "AnyMatching checkpoint has {} consumed members for one task but the ledger limit is {}",
                    task.consumed.len(),
                    d.limits.consumed_limit
                ));
            }
            let members = quarantine_by_task.entry(task.task).or_default();
            members.extend(task.quarantined.iter().map(|entry| entry.member));
        }
        for entry in &snapshot.pending {
            task_keys.insert(entry.task);
            quarantine_by_task
                .entry(entry.task)
                .or_default()
                .insert(entry.member);
        }
        if task_keys.len() > d.limits.task_limit {
            return Err(format!(
                "AnyMatching checkpoint names {} task keys but the ledger limit is {}",
                task_keys.len(),
                d.limits.task_limit
            ));
        }
        if let Some((_, members)) = quarantine_by_task
            .iter()
            .find(|(_, members)| members.len() > d.limits.quarantine_limit)
        {
            return Err(format!(
                "AnyMatching checkpoint has {} quarantined or pending members for one task but the ledger limit is {}",
                members.len(),
                d.limits.quarantine_limit
            ));
        }
        // All validation passed: build and install every recovered ledger.
        for task in &snapshot.tasks {
            let key = TaskKey {
                scope: task.task[0],
                id: task.task[1],
            };
            let mut consumed: HashSet<Identity> = HashSet::new();
            let mut order: VecDeque<Identity> = VecDeque::new();
            for id in &task.consumed {
                let identity = identity_from_checkpoint(*id);
                if consumed.insert(identity) {
                    order.push_back(identity);
                }
            }
            let recovered_consumed = consumed.clone();
            let mut quarantined: HashMap<Identity, QuarantinedMember> = HashMap::new();
            let mut recovered_quarantined: HashSet<Identity> = HashSet::new();
            for entry in &task.quarantined {
                let id = identity_from_checkpoint(entry.member);
                quarantined.insert(
                    id,
                    QuarantinedMember {
                        id,
                        since_us: entry.since_us,
                        reason: reason_from_checkpoint(entry.reason),
                    },
                );
                recovered_quarantined.insert(id);
            }
            d.tasks.insert(
                key,
                TaskLedger {
                    consumed,
                    order,
                    quarantined,
                    recovered_consumed,
                    recovered_quarantined,
                    created: snapshot.captured_us,
                    last_active: task.last_active_us,
                },
            );
        }
        let captured_us = snapshot.captured_us;
        for entry in &snapshot.pending {
            let key = TaskKey {
                scope: entry.task[0],
                id: entry.task[1],
            };
            let id = identity_from_checkpoint(entry.member);
            let ledger = d.tasks.entry(key).or_insert_with(|| TaskLedger {
                created: captured_us,
                last_active: captured_us,
                ..TaskLedger::default()
            });
            if !ledger.quarantined.contains_key(&id) {
                ledger.quarantined.insert(
                    id,
                    QuarantinedMember {
                        id,
                        since_us: captured_us,
                        reason: QuarantineReason::Uncertain,
                    },
                );
                ledger.recovered_quarantined.insert(id);
            }
        }
        d.clock = d.clock.max(captured_us);
        Ok(())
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
    pub(crate) fn scoped(&self, task: TaskKey) -> Option<Self> {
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
    pub(crate) fn bind(&self, stream: Stream) {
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

#[cfg(test)]
mod lifecycle_notice_tests {
    use super::*;

    fn identity(object: u64) -> Identity {
        Identity {
            namespace: 1,
            object,
            generation: 1,
        }
    }

    fn empty_dynamic_set(limits: LedgerLimits) -> TargetSet {
        TargetSet::with_source(
            Roi::new(0, 0, 10, 10).unwrap(),
            1_000_000,
            |_: u64| -> Option<Observation> { None },
            limits,
        )
        .expect("positive limits create a dynamic set")
    }

    /// Queue behaviour at the real default capacity: 64 task keys × 64
    /// quarantined members = 4096 resident entries. Every transition is queued
    /// individually; the last allowed slot and one replacement after an
    /// operator removal each yield exactly one notice. No 65th task or 65th
    /// member per task is constructed (the private `quarantine` helper is not
    /// allowed to bypass the production task/quarantine capacity model).
    #[test]
    fn quarantine_notices_stay_incremental_at_default_4096_capacity() {
        let limits = LedgerLimits::new(2_000_000, 60_000_000);
        let set = empty_dynamic_set(limits);
        let scene = Scene {
            namespace: 1,
            epoch: 1,
        };
        let per_task = limits.quarantine_limit;
        let total = limits.task_limit * per_task;
        {
            let mut d = set.ledger().expect("dynamic ledger");
            d.scene = Some(scene);
            // Fill the first 4095 legal task/member slots. The final task holds
            // 63 entries so the next single transition can reach full Q legally.
            for task_index in 0..limits.task_limit {
                let task = TaskKey {
                    scope: 11,
                    id: task_index as u64,
                };
                let entries = if task_index + 1 == limits.task_limit {
                    per_task - 1
                } else {
                    per_task
                };
                for member_index in 0..entries {
                    d.quarantine(
                        task,
                        identity(member_index as u64 + 1),
                        scene,
                        QuarantineReason::Uncertain,
                        1_000 + (task_index * per_task + member_index) as u64,
                    );
                }
            }
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total - 1,
                "Q is one below full production capacity",
            );
        }

        // Each initial transition is queued once, in deterministic fill order.
        let notices = set.take_quarantine_notices();
        assert_eq!(notices.len(), total - 1);
        assert_eq!(
            notices.first(),
            Some(&(
                TaskKey { scope: 11, id: 0 },
                QuarantinedMember {
                    id: identity(1),
                    since_us: 1_000,
                    reason: QuarantineReason::Uncertain,
                }
            ))
        );
        assert!(set.take_quarantine_notices().is_empty(), "draining consumed the queue");

        // The one remaining slot on an already-retained task is a production-
        // reachable new transition. It alone yields exactly one notice; the
        // resident 4095 entries are neither copied nor re-announced.
        let last_task = TaskKey {
            scope: 11,
            id: (limits.task_limit - 1) as u64,
        };
        let last_member = identity(per_task as u64);
        {
            let mut d = set.ledger().expect("dynamic ledger");
            assert_eq!(
                d.tasks.get(&last_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task - 1),
            );
            assert!(d.touch(last_task, 60_000), "existing task remains within task_limit");
            d.quarantine(
                last_task,
                last_member,
                scene,
                QuarantineReason::NoDeviceReport,
                60_000,
            );
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total,
                "Q reaches exactly 4096 inside production limits",
            );
            assert_eq!(
                d.tasks.get(&last_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task),
            );
        }
        let last = set.take_quarantine_notices();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].0, last_task);
        assert_eq!(last[0].1.id, last_member);
        assert_eq!(last[0].1.reason, QuarantineReason::NoDeviceReport);
        assert_eq!(last[0].1.since_us, 60_000);
        assert!(set.take_quarantine_notices().is_empty());
        assert_eq!(set.quarantine_entries().len(), total);

        // Repeated sweeps at full Q do no reporting work and keep every entry.
        for at in [70_000u64, 100_000, 500_000] {
            assert_eq!(set.sweep(at), Swept::default());
            assert!(set.take_quarantine_notices().is_empty());
        }
        assert_eq!(set.quarantine_entries().len(), total);

        // An operator removal followed by one new uncertain outcome in the
        // existing task refills the slot (Q remains 4096, tasks remains 64).
        // Only that one transition is announced.
        let first_task = TaskKey { scope: 11, id: 0 };
        let replacement = identity(9_999);
        {
            let mut d = set.ledger().expect("dynamic ledger");
            assert!(d
                .tasks
                .get_mut(&first_task)
                .and_then(|ledger| ledger.quarantined.remove(&identity(1)))
                .is_some());
            assert!(d.touch(first_task, 61_000));
            d.quarantine(
                first_task,
                replacement,
                scene,
                QuarantineReason::Uncertain,
                61_000,
            );
            assert_eq!(d.tasks.len(), limits.task_limit);
            assert_eq!(
                d.tasks.values().map(|ledger| ledger.quarantined.len()).sum::<usize>(),
                total,
            );
            assert_eq!(
                d.tasks.get(&first_task).map(|ledger| ledger.quarantined.len()),
                Some(per_task),
            );
        }
        let replacement_notice = set.take_quarantine_notices();
        assert_eq!(replacement_notice.len(), 1);
        assert_eq!(replacement_notice[0].0, first_task);
        assert_eq!(replacement_notice[0].1.id, replacement);
        assert_eq!(replacement_notice[0].1.since_us, 61_000);
        assert!(set.take_quarantine_notices().is_empty());
        assert_eq!(set.quarantine_entries().len(), total);
    }

    /// A seal clears the old task ledgers; any notices still queued for them
    /// become void under the same lock and cannot be broadcast later.
    #[test]
    fn seal_scene_discards_queued_notices_of_the_cleared_tasks() {
        let set = empty_dynamic_set(LedgerLimits::new(2_000_000, 60_000_000));
        let scene = Scene {
            namespace: 1,
            epoch: 1,
        };
        let task = TaskKey { scope: 13, id: 1 };
        {
            let mut d = set.ledger().expect("dynamic ledger");
            d.scene = Some(scene);
            d.quarantine(
                task,
                identity(7),
                scene,
                QuarantineReason::Uncertain,
                100,
            );
            assert_eq!(d.quarantine_notices.len(), 1);
            assert_eq!(d.seal_scene(101), Swept::default());
            assert!(d.scene.is_none());
            assert!(d.tasks.is_empty());
            assert!(d.quarantine_notices.is_empty(), "sealed old-task notices are void");
        }
        assert!(set.take_quarantine_notices().is_empty());
        assert!(set.quarantine_entries().is_empty());
    }
}

#[cfg(test)]
mod recovery_fence_tests {
    use super::*;
    use crate::checkpoint::{
        ANY_FENCE_CHECKPOINT_VERSION, ANY_FENCE_MAX_BYTES, AnyFenceCheckpoint,
        AnyFencePendingCheckpoint, AnyFenceQuarantineCheckpoint, AnyFenceReasonCheckpoint,
        AnyFenceTaskCheckpoint,
    };

    const CAPTURED: u64 = 1_000;

    fn identity(object: u64) -> Identity {
        Identity {
            namespace: 1,
            object,
            generation: 1,
        }
    }
    fn identity_tuple(object: u64) -> [u64; 3] {
        [1, object, 1]
    }
    fn task(id: u64) -> TaskKey {
        TaskKey { scope: 7, id }
    }
    fn task_tuple(task: TaskKey) -> [u64; 2] {
        [task.scope, task.id]
    }
    fn scene(epoch: u64) -> Scene {
        Scene {
            namespace: 1,
            epoch,
        }
    }
    fn limits() -> LedgerLimits {
        LedgerLimits::new(2_000_000, 60_000_000)
    }
    fn tiny_limits() -> LedgerLimits {
        LedgerLimits {
            lease_ttl_us: 10_000,
            task_ttl_us: 10_000,
            consumed_limit: 2,
            quarantine_limit: 2,
            task_limit: 1,
        }
    }
    fn observation(scene: Scene, version: u64, captured_us: u64, ids: &[u64]) -> Observation {
        Observation {
            scene,
            version,
            captured_us,
            members: ids
                .iter()
                .map(|object| Member {
                    id: Identity {
                        namespace: scene.namespace,
                        object: *object,
                        generation: 1,
                    },
                    bounds: Roi::new(10, 10, 20, 20).unwrap(),
                    visible: true,
                })
                .collect(),
        }
    }
    fn source_set(limits: LedgerLimits) -> (TargetSet, Arc<Mutex<Option<Observation>>>) {
        let cell: Arc<Mutex<Option<Observation>>> = Arc::new(Mutex::new(None));
        let source = cell.clone();
        let set = TargetSet::with_source(
            Roi::new(0, 0, 100, 100).unwrap(),
            1_000_000,
            move |_now| source.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            limits,
        )
        .unwrap();
        (set, cell)
    }
    fn empty_set(limits: LedgerLimits) -> TargetSet {
        source_set(limits).0
    }
    fn fence_snapshot(
        tasks: Vec<AnyFenceTaskCheckpoint>,
        pending: Vec<AnyFencePendingCheckpoint>,
        captured_us: u64,
    ) -> AnyFenceCheckpoint {
        AnyFenceCheckpoint {
            version: ANY_FENCE_CHECKPOINT_VERSION,
            captured_us,
            tasks,
            pending,
        }
    }
    fn task_fence(
        task: TaskKey,
        consumed: Vec<u64>,
        quarantined: Vec<(u64, AnyFenceReasonCheckpoint, u64)>,
        last_active_us: u64,
    ) -> AnyFenceTaskCheckpoint {
        AnyFenceTaskCheckpoint {
            task: task_tuple(task),
            consumed: consumed.into_iter().map(identity_tuple).collect(),
            quarantined: quarantined
                .into_iter()
                .map(|(object, reason, since_us)| AnyFenceQuarantineCheckpoint {
                    member: identity_tuple(object),
                    reason,
                    since_us,
                })
                .collect(),
            last_active_us,
        }
    }

    #[test]
    fn checkpoint_restore_preserves_consumed_quarantine_and_converts_pending_to_uncertain() {
        let set = empty_set(limits());
        let first = task(1);
        let second = task(2);
        let third = task(3);
        let snapshot = fence_snapshot(
            vec![
                task_fence(
                    first,
                    vec![1, 2],
                    vec![(3, AnyFenceReasonCheckpoint::SuccessWithoutDeviceSuccess, 120)],
                    200,
                ),
                task_fence(
                    second,
                    Vec::new(),
                    vec![(3, AnyFenceReasonCheckpoint::NoDeviceReport, 130)],
                    210,
                ),
            ],
            vec![
                AnyFencePendingCheckpoint {
                    task: task_tuple(first),
                    member: identity_tuple(5),
                    expires_us: 9_000,
                },
                AnyFencePendingCheckpoint {
                    task: task_tuple(third),
                    member: identity_tuple(4),
                    expires_us: 8_000,
                },
            ],
            CAPTURED,
        );
        snapshot.validate().unwrap();
        set.checkpoint_restore(&snapshot).unwrap();

        let stats = set.ledger_stats(first);
        assert_eq!((stats.consumed, stats.quarantined, stats.held), (2, 2, 0), "{stats:?}");
        assert_eq!(stats.last_active_us, Some(200));
        let quarantined = set.quarantined(first);
        assert_eq!(
            quarantined,
            vec![
                QuarantinedMember {
                    id: identity(3),
                    since_us: 120,
                    reason: QuarantineReason::SuccessWithoutDeviceSuccess,
                },
                QuarantinedMember {
                    id: identity(5),
                    since_us: CAPTURED,
                    reason: QuarantineReason::Uncertain,
                },
            ],
            "original quarantine keeps reason/since; pending lease became uncertain at capture"
        );
        let stats2 = set.ledger_stats(second);
        assert_eq!((stats2.consumed, stats2.quarantined, stats2.held), (0, 1, 0));
        assert_eq!(
            set.quarantined(second),
            vec![QuarantinedMember {
                id: identity(3),
                since_us: 130,
                reason: QuarantineReason::NoDeviceReport,
            }]
        );
        let stats3 = set.ledger_stats(third);
        assert_eq!((stats3.consumed, stats3.quarantined, stats3.held), (0, 1, 0));
        assert_eq!(stats3.last_active_us, Some(CAPTURED));
        assert_eq!(
            set.quarantined(third),
            vec![QuarantinedMember {
                id: identity(4),
                since_us: CAPTURED,
                reason: QuarantineReason::Uncertain,
            }]
        );
        assert_eq!(set.quarantine_entries().len(), 4);
        assert_eq!(set.next_deadline_us(CAPTURED + 1), None, "recovered fences offer no wake");
        assert_eq!(set.sweep(CAPTURED + 10 * limits().task_ttl_us), Swept::default());
        assert_eq!(set.ledger_stats(first).consumed, 2, "consumed fences do not idle-expire");
        let _ = set.seal_scene(CAPTURED + 100);
        assert_eq!((set.ledger_stats(first).consumed, set.ledger_stats(first).quarantined), (2, 2));

        let exported = set.checkpoint_export(5_000).unwrap().expect("fences export on re-checkpoint");
        assert_eq!(exported.captured_us, 5_000);
        assert!(exported.pending.is_empty(), "pending became explicit quarantine fences");
        assert_eq!(exported.tasks.len(), 3);
        let first_export = exported.tasks.iter().find(|entry| entry.task == task_tuple(first)).unwrap();
        assert_eq!(first_export.consumed, vec![identity_tuple(1), identity_tuple(2)]);
        assert_eq!(first_export.quarantined.len(), 2);
        assert_eq!(first_export.last_active_us, 200);
        let copy = empty_set(limits());
        copy.checkpoint_restore(&exported).unwrap();
        assert_eq!(copy.quarantined(first), quarantined);
        assert_eq!(copy.ledger_stats(third).quarantined, 1);
    }

    #[test]
    fn recovered_fences_survive_first_observation_scene_switch_and_object_reappearance() {
        let (set, source) = source_set(limits());
        let task_a = task(10);
        let snapshot = fence_snapshot(
            vec![task_fence(
                task_a,
                vec![1],
                vec![(2, AnyFenceReasonCheckpoint::Uncertain, 110)],
                100,
            )],
            Vec::new(),
            CAPTURED,
        );
        set.checkpoint_restore(&snapshot).unwrap();
        assert_eq!((set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined), (1, 1));

        // First observed scene after restore.
        *source.lock().unwrap() = Some(observation(scene(1), 1, 1_000, &[1, 2, 3]));
        assert!(set.refresh(1_100));
        assert_eq!(
            (set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined),
            (1, 1),
            "first Scene observe must not clear recovered fences"
        );

        // Observation gap + object-number reappearance without generation bump:
        // ordinary consumed entries are forgotten, recovered fences are not.
        *source.lock().unwrap() = Some(observation(scene(1), 2, 1_101, &[2, 3]));
        assert!(set.refresh(1_102));
        *source.lock().unwrap() = Some(observation(scene(1), 3, 1_103, &[1, 2, 3]));
        assert!(set.refresh(1_104));
        assert_eq!(set.ledger_stats(task_a).consumed, 1, "recovered consumed survives reappearance");
        assert_eq!(set.ledger_stats(task_a).quarantined, 1);

        // A real new Scene resets ordinary ledgers but not recovered fences.
        *source.lock().unwrap() = Some(observation(scene(2), 4, 2_000, &[1, 2, 3]));
        assert!(set.refresh(2_100));
        assert_eq!(
            (set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined, set.ledger_stats(task_a).held),
            (1, 1, 0),
            "new scene keeps recovered fences"
        );
        assert_eq!(set.quarantined(task_a)[0].since_us, 110);

        // Host epoch seal (after withdrawing the source) keeps them as well.
        *source.lock().unwrap() = None;
        assert_eq!(set.seal_scene(2_200), Swept::default());
        assert_eq!(set.snapshot(), None);
        assert_eq!((set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined), (1, 1));

        // Another fresh scene after seal still cannot clear the fence.
        *source.lock().unwrap() = Some(observation(scene(3), 5, 3_000, &[1, 2]));
        assert!(set.refresh(3_100));
        assert_eq!((set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined), (1, 1));
        assert_eq!(set.sweep(3_000 + 10 * limits().task_ttl_us), Swept::default());
        assert_eq!(set.quarantine_entries().len(), 1);
    }

    #[test]
    fn runtime_entries_and_recovered_fences_keep_distinct_lifetimes() {
        let (set, source) = source_set(limits());
        let task_a = task(21);
        let task_b = task(22);
        let snapshot = fence_snapshot(
            vec![
                task_fence(
                    task_a,
                    vec![1],
                    vec![(2, AnyFenceReasonCheckpoint::Uncertain, 110)],
                    100,
                ),
                task_fence(task_b, vec![4], Vec::new(), 100),
            ],
            Vec::new(),
            CAPTURED,
        );
        set.checkpoint_restore(&snapshot).unwrap();
        *source.lock().unwrap() = Some(observation(scene(1), 1, 1_000, &[1, 2, 3, 4, 5]));
        assert!(set.refresh(1_100));
        {
            let mut d = set.ledger().unwrap();
            // Ordinary runtime entries for the same task keys.
            d.consume(task_a, identity(3), scene(1), 1_500);
            d.consume(task_b, identity(3), scene(1), 1_500);
            assert_eq!(d.tasks.get(&task_a).map(|l| l.consumed.len()), Some(2));
            assert_eq!(d.tasks.get(&task_b).map(|l| l.consumed.len()), Some(2));
            assert_eq!(d.tasks.get(&task_a).map(|l| l.recovered_consumed.len()), Some(1));
        }
        let due = 1_500 + limits().task_ttl_us + 1;
        assert_eq!(set.next_deadline_us(1_500), Some(due));
        let swept = set.sweep(due);
        assert_eq!(swept.tasks, 1, "only task_b's ordinary consumed entry was idle-reclaimed");
        let stats_a = set.ledger_stats(task_a);
        assert_eq!((stats_a.consumed, stats_a.quarantined), (2, 1), "quarantine keeps task_a undecided");
        let stats_b = set.ledger_stats(task_b);
        assert_eq!((stats_b.consumed, stats_b.quarantined), (1, 0), "recovered consumed stays; ordinary consumed dropped");
        {
            let mut d = set.ledger().unwrap();
            d.quarantine(task_b, identity(5), scene(1), QuarantineReason::Uncertain, due + 5);
            assert_eq!(d.tasks.get(&task_b).map(|l| l.quarantined.len()), Some(1));
            assert_eq!(d.tasks.get(&task_b).map(|l| l.recovered_quarantined.len()), Some(0));
        }

        // New scene: ordinary runtime entries are cleared, recovered fences stay.
        *source.lock().unwrap() = Some(observation(scene(2), 2, due + 10, &[1, 2, 3, 4, 5]));
        assert!(set.refresh(due + 20));
        let stats_a = set.ledger_stats(task_a);
        assert_eq!((stats_a.consumed, stats_a.quarantined), (1, 1), "runtime consumed id3 was scene-scoped");
        let stats_b = set.ledger_stats(task_b);
        assert_eq!((stats_b.consumed, stats_b.quarantined), (1, 0), "runtime quarantine id5 was scene-scoped");
    }

    #[test]
    fn operator_resolution_confirm_and_release_change_recovered_fences_only_explicitly() {
        let set = empty_set(limits());
        let task_a = task(31);
        let task_b = task(32);
        let task_c = task(33);
        let task_d = task(34);
        let snapshot = fence_snapshot(
            vec![
                task_fence(
                    task_a,
                    vec![1],
                    vec![(2, AnyFenceReasonCheckpoint::Uncertain, 110)],
                    100,
                ),
                task_fence(task_b, vec![4], Vec::new(), 100),
                task_fence(task_c, Vec::new(), vec![(5, AnyFenceReasonCheckpoint::NoDeviceReport, 120)], 100),
                task_fence(task_d, Vec::new(), vec![(6, AnyFenceReasonCheckpoint::Unconfirmed, 130)], 100),
            ],
            vec![AnyFencePendingCheckpoint {
                task: task_tuple(task_a),
                member: identity_tuple(3),
                expires_us: 8_000,
            }],
            CAPTURED,
        );
        set.checkpoint_restore(&snapshot).unwrap();

        // No scene is active: an operator may still inspect and dispose of a
        // recovered quarantine, but confirm must be refused while it exists.
        assert!(!set.confirm_task(task_a, 600));
        assert_eq!((set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined), (1, 2));
        assert_eq!(set.resolve_quarantine_host(task_a, identity(99), Resolution::Released, 700), (Disposition::Unknown, None));
        let (disposition, previous) = set.resolve_quarantine_host(task_a, identity(3), Resolution::Consumed, 700);
        assert_eq!(disposition, Disposition::Consumed);
        let previous = previous.expect("resolved recovered quarantine is returned");
        assert_eq!(previous.id, identity(3));
        assert_eq!(previous.since_us, CAPTURED);
        assert_eq!(previous.reason, QuarantineReason::Uncertain);
        let stats = set.ledger_stats(task_a);
        assert_eq!((stats.consumed, stats.quarantined), (2, 1), "Consumed moves the member but keeps it deduplicated");
        assert_eq!(set.quarantined(task_a).len(), 1);
        // The Consumed resolution is itself a recovered fence for later scenes.
        let _ = set.seal_scene(750);
        assert_eq!(set.ledger_stats(task_a).consumed, 2);
        // The original quarantined member still needs an explicit disposition.
        let (disposition, previous) = set.resolve_quarantine_host(task_a, identity(2), Resolution::Released, 800);
        assert_eq!(disposition, Disposition::Released);
        assert_eq!(previous.map(|entry| (entry.reason, entry.since_us)), Some((QuarantineReason::Uncertain, 110)));
        assert_eq!((set.ledger_stats(task_a).consumed, set.ledger_stats(task_a).quarantined), (2, 0));
        assert!(set.confirm_task(task_a, 900), "confirm is allowed once recovered quarantine is resolved");
        let cleared = set.ledger_stats(task_a);
        assert_eq!((cleared.consumed, cleared.quarantined, cleared.last_active_us), (0, 0, None));

        assert!(set.confirm_task(task_b, 900), "consumed-only recovered key is confirmed explicitly");
        assert_eq!(set.ledger_stats(task_b).consumed, 0);
        assert!(set.release_task(task_d, 1_000), "raw explicit release also clears a recovered key");
        assert_eq!(set.ledger_stats(task_d).quarantined, 0);
        let released = set.resolve_quarantine(task_c, identity(5), Resolution::Released, 1_000);
        assert_eq!(released, Disposition::Released);
        assert_eq!(set.ledger_stats(task_c).quarantined, 0);
        assert!(set.quarantine_entries().is_empty());
    }

    #[test]
    fn restored_fence_pins_full_task_limit_and_restore_rejects_over_live_limits() {
        let limits = tiny_limits();
        let valid = fence_snapshot(
            vec![task_fence(task(1), vec![1, 2], Vec::new(), 100)],
            Vec::new(),
            CAPTURED,
        );
        valid.validate().unwrap();

        let set = empty_set(limits);
        set.checkpoint_restore(&valid).unwrap();
        {
            let mut d = set.ledger().unwrap();
            assert!(!d.touch(task(2), 200), "a recovered fence pins its task-limit slot against eviction");
            assert_eq!(d.tasks.len(), 1);
        }
        assert!(set.checkpoint_restore(&valid).is_err(), "restore only into a fresh dynamic set");
        assert_eq!(set.ledger_stats(task(1)).consumed, 2, "refused second restore changed nothing");

        // Live limits smaller than the versioned format limits reject before
        // mutating anything instead of trimming the fence.
        let too_many_consumed = fence_snapshot(
            vec![task_fence(task(1), vec![1, 2, 3], Vec::new(), 100)],
            Vec::new(),
            CAPTURED,
        );
        too_many_consumed.validate().expect("format allows this, live limit does not");
        let rejected = empty_set(limits);
        assert!(rejected.checkpoint_restore(&too_many_consumed).is_err());
        assert_eq!(rejected.ledger_stats(task(1)), LedgerStats::default(), "no partial restore");

        let too_many_quarantined = fence_snapshot(
            vec![task_fence(
                task(1),
                Vec::new(),
                vec![
                    (1, AnyFenceReasonCheckpoint::Uncertain, 1),
                    (2, AnyFenceReasonCheckpoint::Uncertain, 2),
                    (3, AnyFenceReasonCheckpoint::Uncertain, 3),
                ],
                100,
            )],
            Vec::new(),
            CAPTURED,
        );
        too_many_quarantined.validate().unwrap();
        let rejected = empty_set(limits);
        assert!(rejected.checkpoint_restore(&too_many_quarantined).is_err());
        assert!(rejected.quarantine_entries().is_empty());

        let too_many_tasks = fence_snapshot(
            vec![
                task_fence(task(1), vec![1], Vec::new(), 100),
                task_fence(task(2), vec![2], Vec::new(), 100),
            ],
            Vec::new(),
            CAPTURED,
        );
        too_many_tasks.validate().unwrap();
        let rejected = empty_set(limits);
        assert!(rejected.checkpoint_restore(&too_many_tasks).is_err());
        assert_eq!(rejected.ledger_stats(task(1)), LedgerStats::default());

        let too_many_pending = fence_snapshot(
            Vec::new(),
            vec![
                AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(1), expires_us: 1 },
                AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(2), expires_us: 2 },
                AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(3), expires_us: 3 },
            ],
            CAPTURED,
        );
        too_many_pending.validate().unwrap();
        let rejected = empty_set(limits);
        assert!(rejected.checkpoint_restore(&too_many_pending).is_err());
        assert!(rejected.quarantine_entries().is_empty());

        // Explicit release frees the pinned slot for later ordinary tasks.
        let reopened = empty_set(limits);
        reopened.checkpoint_restore(&valid).unwrap();
        {
            let mut d = reopened.ledger().unwrap();
            assert!(d.release(task(1), 300));
            assert!(d.touch(task(2), 400));
        }
    }

    #[test]
    fn format_validation_and_decode_reject_bad_or_over_limit_fence_snapshots() {
        let base = fence_snapshot(
            vec![task_fence(task(1), vec![1], vec![(2, AnyFenceReasonCheckpoint::Uncertain, 10)], 100)],
            Vec::new(),
            CAPTURED,
        );
        base.validate().unwrap();

        let mut wrong_version = base.clone();
        wrong_version.version = 2;
        assert!(wrong_version.validate().is_err());
        let mut zero_version = base.clone();
        zero_version.version = 0;
        assert!(zero_version.validate().is_err());

        let many_tasks = fence_snapshot(
            (0..=64u64).map(|index| task_fence(task(index), vec![1], Vec::new(), 100)).collect(),
            Vec::new(),
            CAPTURED,
        );
        assert!(many_tasks.validate().is_err(), "65 task fences exceed the format bound");

        let many_consumed = fence_snapshot(
            vec![task_fence(task(1), (1..=4_097).collect(), Vec::new(), 100)],
            Vec::new(),
            CAPTURED,
        );
        assert!(many_consumed.validate().is_err(), "4097 consumed exceed the per-task bound");

        let many_quarantined = fence_snapshot(
            vec![task_fence(
                task(1),
                Vec::new(),
                (1..=65).map(|object| (object, AnyFenceReasonCheckpoint::Uncertain, object)).collect(),
                100,
            )],
            Vec::new(),
            CAPTURED,
        );
        assert!(many_quarantined.validate().is_err(), "65 quarantined exceed the per-task bound");

        let combined = fence_snapshot(
            vec![task_fence(
                task(1),
                Vec::new(),
                (1..=64).map(|object| (object, AnyFenceReasonCheckpoint::Uncertain, object)).collect(),
                100,
            )],
            vec![AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(65), expires_us: 100 }],
            CAPTURED,
        );
        assert!(combined.validate().is_err(), "quarantine + pending distinct members exceed the per-task bound");

        let duplicate_tasks = fence_snapshot(
            vec![
                task_fence(task(1), vec![1], Vec::new(), 100),
                task_fence(task(1), vec![2], Vec::new(), 100),
            ],
            Vec::new(),
            CAPTURED,
        );
        assert!(duplicate_tasks.validate().is_err());
        let duplicate_consumed = fence_snapshot(
            vec![AnyFenceTaskCheckpoint {
                task: task_tuple(task(1)),
                consumed: vec![identity_tuple(1), identity_tuple(1)],
                quarantined: Vec::new(),
                last_active_us: 100,
            }],
            Vec::new(),
            CAPTURED,
        );
        assert!(duplicate_consumed.validate().is_err());
        let duplicate_quarantined = fence_snapshot(
            vec![AnyFenceTaskCheckpoint {
                task: task_tuple(task(1)),
                consumed: Vec::new(),
                quarantined: vec![
                    AnyFenceQuarantineCheckpoint { member: identity_tuple(1), reason: AnyFenceReasonCheckpoint::Uncertain, since_us: 1 },
                    AnyFenceQuarantineCheckpoint { member: identity_tuple(1), reason: AnyFenceReasonCheckpoint::Uncertain, since_us: 2 },
                ],
                last_active_us: 100,
            }],
            Vec::new(),
            CAPTURED,
        );
        assert!(duplicate_quarantined.validate().is_err());
        let duplicate_pending = fence_snapshot(
            Vec::new(),
            vec![
                AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(1), expires_us: 1 },
                AnyFencePendingCheckpoint { task: task_tuple(task(1)), member: identity_tuple(1), expires_us: 2 },
            ],
            CAPTURED,
        );
        assert!(duplicate_pending.validate().is_err());
        let empty_task = fence_snapshot(
            vec![AnyFenceTaskCheckpoint { task: task_tuple(task(1)), consumed: Vec::new(), quarantined: Vec::new(), last_active_us: 100 }],
            Vec::new(),
            CAPTURED,
        );
        assert!(empty_task.validate().is_err());

        // Serde itself fails closed on unknown fields and reason strings; only
        // the fixed four reason names round-trip.
        let json = serde_json::to_value(&base).unwrap();
        let mut unknown_field = json.clone();
        unknown_field["tasks"][0]["natural_language"] = serde_json::json!("secret");
        assert!(serde_json::from_value::<AnyFenceCheckpoint>(unknown_field).is_err());
        let mut bad_reason = json.clone();
        bad_reason["tasks"][0]["quarantined"][0]["reason"] = serde_json::json!("maybe");
        assert!(serde_json::from_value::<AnyFenceCheckpoint>(bad_reason).is_err());
        let mut unknown_version = json.clone();
        unknown_version["version"] = serde_json::json!(99);
        let parsed: AnyFenceCheckpoint = serde_json::from_value(unknown_version).unwrap();
        assert!(parsed.validate().is_err());
        for reason in [
            AnyFenceReasonCheckpoint::Uncertain,
            AnyFenceReasonCheckpoint::SuccessWithoutDeviceSuccess,
            AnyFenceReasonCheckpoint::NoDeviceReport,
            AnyFenceReasonCheckpoint::Unconfirmed,
        ] {
            let value = serde_json::to_value(reason).unwrap();
            assert_eq!(serde_json::from_value::<AnyFenceReasonCheckpoint>(value).unwrap(), reason);
        }
        assert_eq!(serde_json::to_value(AnyFenceReasonCheckpoint::SuccessWithoutDeviceSuccess).unwrap(), serde_json::json!("success_without_device_success"));

        // A published (non-dynamic) set has no Any task ledger to snapshot or
        // restore.
        let published = TargetSet::new(Roi::new(0, 0, 100, 100).unwrap(), 1_000);
        assert_eq!(published.checkpoint_export(0), Ok(None));
        assert!(published.checkpoint_restore(&base).is_err());
    }

    #[test]
    fn full_capacity_recovered_fences_roundtrip_without_loss() {
        let limits = limits();
        let mut tasks = Vec::new();
        let full_consumed: Vec<u64> = (1..=limits.consumed_limit as u64).collect();
        tasks.push(task_fence(task(0), full_consumed, Vec::new(), 100));
        for index in 1..limits.task_limit as u64 {
            let quarantined: Vec<(u64, AnyFenceReasonCheckpoint, u64)> = (1..=limits.quarantine_limit as u64)
                .map(|object| {
                    let reason = match object % 4 {
                        0 => AnyFenceReasonCheckpoint::Uncertain,
                        1 => AnyFenceReasonCheckpoint::SuccessWithoutDeviceSuccess,
                        2 => AnyFenceReasonCheckpoint::NoDeviceReport,
                        _ => AnyFenceReasonCheckpoint::Unconfirmed,
                    };
                    (object, reason, index * 1_000 + object)
                })
                .collect();
            tasks.push(AnyFenceTaskCheckpoint {
                task: task_tuple(task(index)),
                consumed: Vec::new(),
                quarantined: quarantined
                    .into_iter()
                    .map(|(object, reason, since_us)| AnyFenceQuarantineCheckpoint {
                        member: identity_tuple(object),
                        reason,
                        since_us,
                    })
                    .collect(),
                last_active_us: 200 + index,
            });
        }
        let snapshot = fence_snapshot(tasks, Vec::new(), CAPTURED);
        snapshot.validate().unwrap();
        let summary = snapshot.summary();
        assert_eq!(summary.tasks, limits.task_limit);
        assert_eq!(summary.consumed, limits.consumed_limit);
        assert_eq!(summary.quarantined, (limits.task_limit - 1) * limits.quarantine_limit);
        let serialized = serde_json::to_vec(&snapshot).unwrap().len();
        assert!(serialized <= ANY_FENCE_MAX_BYTES, "full legal fence snapshot fits the byte bound: {serialized}");

        let set = empty_set(limits);
        set.checkpoint_restore(&snapshot).unwrap();
        assert_eq!(set.ledger_stats(task(0)).consumed, limits.consumed_limit);
        assert_eq!(set.ledger_stats(task(0)).quarantined, 0);
        assert_eq!(set.quarantined(task(0)).len(), 0);
        for index in 1..limits.task_limit as u64 {
            let stats = set.ledger_stats(task(index));
            assert_eq!((stats.consumed, stats.quarantined), (0, limits.quarantine_limit), "task {index}");
        }
        assert_eq!(set.quarantine_entries().len(), (limits.task_limit - 1) * limits.quarantine_limit);
        let exported = set.checkpoint_export(9_999).unwrap().expect("full snapshot re-exports");
        assert_eq!(exported.captured_us, 9_999);
        assert_eq!(exported.tasks, snapshot.tasks, "every task, order, reason, since and last_active is preserved");
        assert!(exported.pending.is_empty());
        assert_eq!(exported.summary(), summary);
        assert_eq!(exported.summary().pending, 0);

        // At full recovered consumed capacity, ordinary consumption must not
        // recycle a recovered guard; only an explicit operator Consumed
        // resolution (recovered = true) may recycle the oldest recovered entry
        // to keep the ledger bounded.
        let gated = empty_set(limits);
        gated.checkpoint_restore(&snapshot).unwrap();
        {
            let mut d = gated.ledger().unwrap();
            let ledger = d.tasks.get_mut(&task(0)).unwrap();
            let attacker = identity(50_000);
            assert!(!ledger.consume(attacker, limits.consumed_limit, false));
            assert_eq!(ledger.consumed.len(), limits.consumed_limit, "capacity is still bounded");
            assert!(ledger.consumed.contains(&identity(1)), "oldest recovered guard is not dropped by ordinary work");
            assert!(!ledger.consumed.contains(&attacker));
            assert_eq!(ledger.recovered_consumed.len(), limits.consumed_limit);
            assert!(ledger.consume(attacker, limits.consumed_limit, true));
            assert_eq!(ledger.consumed.len(), limits.consumed_limit);
            assert!(ledger.consumed.contains(&attacker));
            assert!(!ledger.consumed.contains(&identity(1)), "only explicit Consumed recycles the oldest recovered entry");
            assert_eq!(ledger.order.front().copied(), Some(identity(2)));
        }
        assert_eq!(gated.ledger_stats(task(0)).consumed, limits.consumed_limit);
    }

    #[test]
    fn sound_and_publish_reject_duplicates_across_small_and_large_batches() {
        let region = unrestricted_region();
        let target_set = TargetSet::new(region, 10_000);
        let a = Candidate {
            id: identity(1),
            bounds: region,
        };
        assert!(target_set.publish(1, 10, vec![a]));
        assert!(!target_set.publish(2, 11, vec![a, a]));
        let many: Vec<Candidate> = (1..=30)
            .map(|n| Candidate {
                id: identity(n),
                bounds: region,
            })
            .collect();
        assert!(target_set.publish(3, 12, many));
        let mut dup_many: Vec<Candidate> = (1..=30)
            .map(|n| Candidate {
                id: identity(n),
                bounds: region,
            })
            .collect();
        dup_many.push(a);
        assert!(!target_set.publish(4, 13, dup_many));
    }
}

