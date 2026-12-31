use crate::{
    Handle, Kernel, Slot, State, Target, Turn,
    contract::{
        TriggerConfig,
        config::{RpmClass, SourceKind, TargetKind},
    },
    triggers::{Source, Trigger},
};
use std::collections::VecDeque;

const MINUTE: u64 = 60_000_000;

/// Base includes voice. Hard includes both voice and temporary increases.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub base_rpm: usize,
    pub hard_rpm: usize,
    pub voice_rpm: usize,
    pub concurrency: usize,
    pub voice_slots: usize,
}

#[derive(Default)]
struct Pool {
    starts: VecDeque<u64>,
    active: Vec<u64>,
}
impl Pool {
    fn expire(&mut self, now: u64) {
        while self.starts.front().is_some_and(|&t| now.saturating_sub(t) >= MINUTE) {
            self.starts.pop_front();
        }
    }
}

pub(crate) struct Admission {
    limits: Limits,
    normal: Pool,
    voice: Pool,
    extra: Pool,
    boost: Option<(Handle, usize, u64)>,
    voice_source: Option<Handle>,
    now: u64,
    /// Model rounds charged so far, and admission decisions that said no.
    charged: u64,
    refused: u64,
    /// Refusals since the caller last took them, oldest first. Nothing is
    /// dropped: the host takes them after every scheduler pass and after
    /// every `deliver`, so the queue holds at most the refusals of one pass,
    /// which the number of slots bounds.
    refusals: VecDeque<RefusalNotice>,
    /// How many held lanes were released so far. A release is the condition
    /// change a wait for a concurrency or voice slot is parked on: the host
    /// records this epoch with the refusal and offers the item again as soon
    /// as it differs, without waiting for the quota refund instant.
    releases: u64,
    /// Next id for a model lease a macro model step holds. Lease ids live in
    /// a separate high range so they never collide with a turn's sequence.
    next_lease: u64,
    /// Model lanes held by macro model steps, by lane and lease id. They
    /// consume the same per-minute pools (a request start) and the same
    /// `charged` count as a model round, but are not rounds: they ride on the
    /// caller round's concurrency admission and never occupy a round slot.
    leases: Vec<(Lane, u64)>,
}

/// Why an instance was not given a lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The clock went backwards: no decision is made on an older instant.
    Clock,
    /// Every voice slot is taken; a voice release can admit the wait.
    Voice,
    /// A voice slot is free but the voice lane's per-minute quota is spent;
    /// only the real refund can admit the wait, not an unrelated release.
    VoiceQuota,
    /// Every concurrency slot is taken.
    Concurrency,
    /// The per-minute quota is spent.
    Rpm,
    /// A burst exists but does not apply: another instance owns it, or it is
    /// spent or expired.
    Boost,
}

impl Refusal {
    /// The reason as it appears in `admission.denied` and `admission.wait`.
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::Clock => "clock went backwards",
            Refusal::Voice | Refusal::VoiceQuota => "voice quota or slots spent",
            Refusal::Concurrency => "concurrency limit reached",
            Refusal::Rpm => "per-minute quota spent",
            Refusal::Boost => "burst does not apply",
        }
    }
}

/// One admission refusal: who was refused, why, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusalRecord {
    pub handle: Handle,
    pub reason: Refusal,
    pub at_us: u64,
}

/// Keep the attempt's origin until the Host has classified the receipt.
/// A synchronous sender and a retained broadcast can share a subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Attempt {
    Periodic,
    Scheduled,
    Direct,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RefusalNotice {
    pub record: RefusalRecord,
    pub attempt: Attempt,
}

/// The periodic model load of one instance: next slot, period, rounds left, end.
#[derive(Clone, Copy)]
struct Load {
    slot: usize,
    due: u64,
    period_us: u64,
    left: u32,
    expires_us: u64,
}

/// Every live periodic model instance, legacy and contract-configured.
fn periodic(slots: &[Slot]) -> impl Iterator<Item = Load> + '_ {
    slots.iter().enumerate().filter_map(|(slot, s)| {
        if !matches!(
            s.state,
            State::Running | State::PendingGrace | State::InGrace
        ) {
            return None;
        }
        if let Some(c) = &s.config {
            if c.source.kind != SourceKind::Periodic || c.target.kind != TargetKind::Llm {
                return None;
            }
            let period_us = c.source.period_ms.filter(|&ms| ms > 0)?.checked_mul(1000)?;
            let left = c.limits.max_fires.map_or(u32::MAX, |n| {
                n.saturating_sub(u32::try_from(s.fires).unwrap_or(u32::MAX))
            });
            let expires_us = c.limits.expires_at_us.unwrap_or(u64::MAX);
            return (left > 0 && s.runtime.base < expires_us).then_some(Load {
                slot,
                due: s.runtime.base,
                period_us,
                left,
                expires_us,
            });
        }
        let p = s.schedule?;
        let Source::Periodic { period_us, .. } = p.config.source else {
            return None;
        };
        (p.config.target == Target::Llm && p.remaining > 0 && p.due < p.config.expires_us).then_some(
            Load {
                slot,
                due: p.due,
                period_us: period_us.get(),
                left: p.remaining,
                expires_us: p.config.expires_us,
            },
        )
    })
}

// One overdue wakeup may run immediately. All subsequent ticks stay phase aligned.
fn ticks(load: Load, now: u64, end: u64) -> u64 {
    let end = end.min(load.expires_us);
    if end <= now || load.due >= end {
        return 0;
    }
    let skipped = now.saturating_sub(load.due) / load.period_us;
    ((end - load.due).div_ceil(load.period_us) - skipped).min(load.left.into())
}

#[derive(Clone, Copy)]
pub(crate) enum Lane {
    Normal,
    Voice,
    Extra,
}

impl Admission {
    pub(crate) fn next_refund(&self) -> Option<u64> {
        [&self.normal, &self.voice, &self.extra]
            .iter()
            .filter_map(|p| p.starts.front()?.checked_add(MINUTE))
            .min()
    }
    /// The next refund that can actually admit this handle after a refusal
    /// for `reason`. Unlike `next_refund`, pools unrelated to the refusal
    /// do not pull the instant earlier, and a spent/withdrawn boost does not
    /// keep its old extra-lane starts as a candidate. A concurrency or voice
    /// slot wait is parked on the release epoch instead: it has no time.
    pub(crate) fn next_refund_for(&self, h: Handle, reason: Refusal) -> Option<u64> {
        let refund = |pool: &Pool| pool.starts.front()?.checked_add(MINUTE);
        match reason {
            Refusal::Rpm => refund(&self.normal),
            Refusal::VoiceQuota => refund(&self.voice),
            Refusal::Boost => {
                let normal = refund(&self.normal);
                let boost_live = self
                    .boost
                    .is_some_and(|(owner, _, until)| owner == h && self.now < until);
                if boost_live {
                    normal.into_iter().chain(refund(&self.extra)).min()
                } else {
                    normal
                }
            }
            Refusal::Concurrency | Refusal::Voice | Refusal::Clock => None,
        }
    }
    /// Earliest possible shared model start when a pool is full. A
    /// reservation projection alone is not proof of a timed wait. Recheck
    /// live boost ownership on every query without charging a request.
    pub(crate) fn model_pool_refund(&self, owner: Handle, now: u64) -> Option<u64> {
        if now != self.now {
            return None;
        }
        let reason = if self.voice_source == Some(owner) {
            if self.voice.starts.len() < self.limits.voice_rpm {
                return None;
            }
            Refusal::VoiceQuota
        } else {
            if self.normal.starts.len() < self.base() {
                return None;
            }
            if let Some((h, cap, until)) = self.boost
                && h == owner && now < until && self.extra.starts.len() < cap
            {
                return None;
            }
            Refusal::Boost
        };
        self.next_refund_for(owner, reason).filter(|at| *at > now)
    }

    fn base(&self) -> usize {
        self.limits.base_rpm - self.limits.voice_rpm
    }

    pub(crate) fn fits(&self, slots: &[Slot], cfg: Trigger) -> bool {
        let Source::Periodic {
            first_us,
            period_us,
        } = cfg.source
        else {
            return true;
        };
        if cfg.target != Target::Llm {
            return true;
        }
        self.fits_load(
            slots,
            Load {
                slot: usize::MAX,
                due: first_us,
                period_us: period_us.get(),
                left: cfg.max_fires.get(),
                expires_us: cfg.expires_us,
            },
            None,
        )
    }
    /// Whether a contract configuration fits the model quota. `exclude` drops
    /// the load of the slot being replaced.
    pub(crate) fn fits_config(
        &self,
        slots: &[Slot],
        cfg: &TriggerConfig,
        exclude: Option<usize>,
        now: u64,
    ) -> bool {
        if cfg.target.kind != TargetKind::Llm || cfg.source.kind != SourceKind::Periodic {
            return true;
        }
        let Some(period_ms) = cfg.source.period_ms else {
            return true;
        };
        if period_ms == 0 {
            return false;
        }
        self.fits_load(
            slots,
            Load {
                slot: usize::MAX,
                due: crate::triggers::first_slot(cfg, now),
                period_us: period_ms.saturating_mul(1000),
                left: cfg.limits.max_fires.unwrap_or(u32::MAX),
                expires_us: cfg.limits.expires_at_us.unwrap_or(u64::MAX),
            },
            exclude,
        )
    }
    fn fits_load(&self, slots: &[Slot], load: Load, exclude: Option<usize>) -> bool {
        let peak = |l: Load| MINUTE.div_ceil(l.period_us).min(u64::from(l.left));
        let mut left = self.base() as u64;
        for l in periodic(slots) {
            if Some(l.slot) != exclude {
                left = left.saturating_sub(peak(l));
            }
        }
        peak(load) <= left && self.project(slots, 0, Some(load), exclude)
    }

    // Between expirations the projected load only grows. Check just BEFORE
    // each expiry, excluding ticks at that instant. No per-tick simulation.
    fn project(
        &self,
        slots: &[Slot],
        add: usize,
        new: Option<Load>,
        exclude: Option<usize>,
    ) -> bool {
        let history = &self.normal.starts;
        let mut loads = Vec::new();
        loads.extend(periodic(slots).filter(|l| Some(l.slot) != exclude));
        if let Some(load) = new {
            loads.push(load);
        }
        if loads.is_empty() {
            return history.len() + add <= self.base();
        }
        let fits = |end, live: usize| {
            let budget = self.base().saturating_sub(live + add);
            loads
                .iter()
                .copied()
                .try_fold(budget as u64, |left, p| {
                    left.checked_sub(ticks(p, self.now, end))
                })
                .is_some()
        };
        let end = self.now.saturating_add(MINUTE);
        if !fits(end, 0) {
            return false;
        }
        if history.is_empty() || fits(end, history.len()) {
            return true;
        }
        let mut prev = None;
        for (i, &t) in history.iter().enumerate() {
            if prev != Some(t) && !fits(t.saturating_add(MINUTE), history.len() - i) {
                return false;
            }
            prev = Some(t);
        }
        true
    }

    pub(crate) fn advance(&mut self, now: u64) -> Option<()> {
        if now < self.now {
            return None;
        }
        self.now = now;
        self.normal.expire(now);
        self.voice.expire(now);
        self.extra.expire(now);
        Some(())
    }

    pub(crate) fn choose(
        &mut self,
        slots: &[Slot],
        h: Handle,
        now: u64,
        attempt: Attempt,
    ) -> Option<Lane> {
        let reason = match self.advance(now) {
            None => Refusal::Clock,
            Some(()) => match self.choose_lane(slots, h, now, attempt == Attempt::Periodic) {
                Ok(lane) => return Some(lane),
                Err(reason) => reason,
            },
        };
        self.refused += 1;
        self.refusals.push_back(RefusalNotice {
            record: RefusalRecord { handle: h, reason, at_us: now },
            attempt,
        });
        None
    }
    /// The most recent refusal recorded for this handle (used to name the
    /// temporary block stored with a pending broadcast event).
    pub(crate) fn last_refusal(&self, h: Handle) -> Option<Refusal> {
        self.refusals
            .iter()
            .rev()
            .find(|notice| notice.record.handle == h)
            .map(|notice| notice.record.reason)
    }

    fn choose_lane(
        &mut self,
        slots: &[Slot],
        h: Handle,
        now: u64,
        timer: bool,
    ) -> Result<Lane, Refusal> {
        if self.voice_source == Some(h) {
            if self.voice.active.len() >= self.limits.voice_slots {
                return Err(Refusal::Voice);
            }
            if self.voice.starts.len() >= self.limits.voice_rpm {
                return Err(Refusal::VoiceQuota);
            }
            return Ok(Lane::Voice);
        }
        if self.normal.active.len() + self.extra.active.len()
            >= self.limits.concurrency - self.limits.voice_slots
        {
            return Err(Refusal::Concurrency);
        }
        if self.normal.starts.len() < self.base() && (timer || self.project(slots, 1, None, None)) {
            return Ok(Lane::Normal);
        }
        match self.boost {
            Some((owner, cap, until)) if owner == h && now < until && self.extra.starts.len() < cap => {
                Ok(Lane::Extra)
            }
            Some(_) => Err(Refusal::Boost),
            None => Err(Refusal::Rpm),
        }
    }
    pub(crate) fn charge(&mut self, lane: Lane, seq: u64) {
        self.charged += 1;
        let pool = match lane {
            Lane::Normal => &mut self.normal,
            Lane::Voice => &mut self.voice,
            Lane::Extra => &mut self.extra,
        };
        pool.starts.push_back(self.now);
        pool.active.push(seq);
    }
    pub(crate) fn release(&mut self, t: &Turn) {
        for pool in [&mut self.normal, &mut self.voice, &mut self.extra] {
            if let Some(i) = pool.active.iter().position(|&n| n == t.sequence) {
                pool.active.swap_remove(i);
                self.releases = self.releases.wrapping_add(1);
                break;
            }
        }
    }

    /// Try to reserve a model request start on behalf of `h` without
    /// recording an admission refusal. The caller is a macro model step that
    /// waits in its own pending state and retries on the next host pass, so a
    /// refusal is not a refused Trigger round. The lane and quota checks are
    /// the same ones `choose_lane` makes for an ordinary model round; only
    /// the concurrency limit is not applied: that limit counts model rounds,
    /// and this request belongs to the caller round that already holds a lane.
    fn try_model_lease(&mut self, slots: &[Slot], h: Handle, now: u64) -> Result<Lane, Refusal> {
        if self.advance(now).is_none() {
            return Err(Refusal::Clock);
        }
        if self.voice_source == Some(h) {
            if self.voice.starts.len() >= self.limits.voice_rpm {
                return Err(Refusal::VoiceQuota);
            }
            return Ok(Lane::Voice);
        }
        if self.normal.starts.len() < self.base() && self.project(slots, 1, None, None) {
            return Ok(Lane::Normal);
        }
        match self.boost {
            Some((owner, cap, until)) if owner == h && now < until && self.extra.starts.len() < cap => {
                Ok(Lane::Extra)
            }
            Some(_) => Err(Refusal::Boost),
            None => Err(Refusal::Rpm),
        }
    }

    /// Charge one model lease: the request start enters the per-minute pool
    /// and the charged counter, then the lane waits in `leases` until the
    /// stream ends. It never enters `active` (a round's concurrency slot).
    fn charge_model_lease(&mut self, lane: Lane) -> u64 {
        self.next_lease = self.next_lease.wrapping_add(1);
        let lease = (1u64 << 63) | (self.next_lease & !(1u64 << 63));
        self.charged += 1;
        let pool = match lane {
            Lane::Normal => &mut self.normal,
            Lane::Voice => &mut self.voice,
            Lane::Extra => &mut self.extra,
        };
        pool.starts.push_back(self.now);
        self.leases.push((lane, lease));
        lease
    }

    /// Give back a model lease. Idempotent: releasing twice or releasing an
    /// id that was never charged changes nothing. The request start stays in
    /// its per-minute pool (the request was really sent), like a round's.
    fn release_model_lease(&mut self, lease: u64) -> bool {
        match self.leases.iter().position(|(_, id)| *id == lease) {
            Some(index) => {
                self.leases.swap_remove(index);
                true
            }
            None => false,
        }
    }
}

impl Admission {
    /// Why a Trigger budget request cannot be honoured by the admission state
    /// that is configured right now. `None` means the request is either empty
    /// (shared class without a temporary raise) or can be granted. The voice
    /// lane and the temporary raise each have one live owner: a request for a
    /// different instance is refused instead of silently replacing the owner.
    /// `h` is the instance being replaced (`Some`) or `None` for a new one; an
    /// expired raise owns no lane, so a new owner may bind after its TTL.
    pub(crate) fn budget_refusal(
        &self,
        config: &TriggerConfig,
        h: Option<Handle>,
        now: u64,
    ) -> Option<&'static str> {
        let budget = &config.limits.budget;
        let voice = budget.rpm_class == RpmClass::Voice;
        if !voice && budget.burst.is_none() {
            return None;
        }
        if voice {
            if self.limits.voice_slots == 0 || self.limits.voice_rpm == 0 {
                return Some(
                    "rpm_class=voice needs kernel.admission.voice_slots and voice_rpm above zero",
                );
            }
            if config.target.kind != TargetKind::Llm || config.source.kind != SourceKind::External {
                return Some("rpm_class=voice needs a model target with an external source");
            }
            if let Some(owner) = self.voice_source
                && Some(owner) != h
            {
                return Some("another Trigger already owns the reserved voice lane");
            }
        }
        if let Some(extra) = budget.burst {
            if usize::try_from(extra).ok().is_none_or(|extra| {
                extra > self.limits.hard_rpm.saturating_sub(self.limits.base_rpm)
            }) {
                return Some("limits.budget.burst exceeds kernel.admission.hard_rpm - base_rpm");
            }
            if let Some(ttl) = budget.burst_ttl_ms
                && ttl.checked_mul(1000).and_then(|ms| now.checked_add(ms)).is_none()
            {
                return Some("limits.budget.burst_ttl_ms overflows the host clock");
            }
            if voice {
                return Some("rpm_class=voice cannot carry a temporary raise");
            }
            if let Some((owner, _, until)) = self.boost
                && now < until
                && Some(owner) != h
            {
                return Some("another Trigger already owns the temporary raise");
            }
        }
        None
    }
}

impl Kernel {
    pub fn with_limits(capacity: usize, l: Limits) -> Option<Self> {
        if l.base_rpm == 0
            || l.base_rpm > l.hard_rpm
            || l.voice_rpm > l.base_rpm
            || l.concurrency == 0
            || l.voice_slots > l.concurrency
            || (l.voice_slots == 0) != (l.voice_rpm == 0)
        {
            return None;
        }
        let mut k = Self::new(capacity);
        k.admission = Some(Admission {
            limits: l,
            normal: Pool::default(),
            voice: Pool::default(),
            extra: Pool::default(),
            boost: None,
            voice_source: None,
            now: 0,
            charged: 0,
            refused: 0,
            refusals: VecDeque::new(),
            releases: 0,
            next_lease: 0,
            leases: Vec::new(),
        });
        Some(k)
    }
    /// Try to reserve one model request start for a macro model step acting
    /// on behalf of `owner` (its calling round's Trigger). The request is
    /// charged to the same admission ledger as an ordinary model round: one
    /// start in the caller's normal/voice/burst pool and one `charged`
    /// decision. `Ok(None)` means the kernel has no admission configured and
    /// the request is unlimited; `Err(reason)` means no quota is free now and
    /// the caller should retry while its macro budget allows. The returned
    /// lease is released with `release_model_lease`.
    ///
    /// The concurrency limit is a limit on model rounds. A macro model step is
    /// a request inside the already-admitted caller round, so it does not
    /// take a second round slot; charging one here could not be satisfied
    /// while the caller holds its own lane (for example `concurrency == 1`).
    pub fn try_acquire_model_lease(&mut self, owner: Handle, now: u64) -> Result<Option<u64>, Refusal> {
        if self.admission.is_none() {
            return Ok(None);
        }
        let slots = &self.slots;
        let admission = self.admission.as_mut().expect("admission checked above");
        let lane = admission.try_model_lease(slots, owner, now)?;
        Ok(Some(admission.charge_model_lease(lane)))
    }
    /// Release a lease returned by `try_acquire_model_lease`. Returns whether
    /// the lease was held; a second release is harmless.
    pub fn release_model_lease(&mut self, lease: u64) -> bool {
        self.admission
            .as_mut()
            .is_some_and(|admission| admission.release_model_lease(lease))
    }
    /// Cumulative admission charges (including macro model leases) and
    /// decisions that refused a model round. Program rounds are never
    /// charged. A kernel without limits reports `(0, 0)`.
    pub fn admission_charges(&self) -> (u64, u64) {
        self.admission
            .as_ref()
            .map_or((0, 0), |a| (a.charged, a.refused))
    }
    /// Model rounds currently holding a concurrency slot. Macro model
    /// leases share their caller's slot. A kernel without limits holds none.
    pub fn admission_inflight(&self) -> usize {
        self.admission.as_ref().map_or(0, |a| {
            a.normal.active.len() + a.voice.active.len() + a.extra.active.len()
        })
    }
    /// How many admissions have released a held lane so far. A change means
    /// a wait parked for want of a concurrency or voice slot may be admitted
    /// again. A kernel without limits reports zero.
    pub fn admission_release_epoch(&self) -> u64 {
        self.admission.as_ref().map_or(0, |a| a.releases)
    }
    /// The latest instant any kernel clock that gates admission has observed:
    /// the kernel clock and, with limits configured, the admission clock.
    /// A step at or after this floor can make progress; a step before it is
    /// refused with `Refusal::Clock`. This is the wake instant of a wait
    /// parked on a clock refusal.
    pub fn admission_clock_floor_us(&self) -> u64 {
        self.admission
            .as_ref()
            .map_or(self.clock, |a| self.clock.max(a.now))
    }
    /// Whether an admission attempt at `now` has caught up with every kernel
    /// clock, so it can no longer be refused for a backwards clock.
    pub fn admission_clock_is_current(&self, now: u64) -> bool {
        now >= self.admission_clock_floor_us()
    }
    /// The admission refusals since the last call, oldest first: who was
    /// refused, why, and when. A kernel without limits returns none.
    pub fn take_admission_refusals(&mut self) -> Vec<RefusalRecord> {
        self.admission
            .as_mut()
            .map_or(Vec::new(), |a| a.refusals.drain(..).map(|notice| notice.record).collect())
    }
    pub(crate) fn take_admission_notices(&mut self) -> Vec<RefusalNotice> {
        self.admission
            .as_mut()
            .map_or(Vec::new(), |a| a.refusals.drain(..).collect())
    }
    /// Trusted host only. Binding follows the generation, not the slot.
    pub fn bind_voice(&mut self, h: Handle) -> Option<()> {
        let s = self.lookup(h)?;
        let voice = match (&s.config, &s.schedule) {
            (Some(c), _) => {
                c.target.kind == TargetKind::Llm && c.source.kind == SourceKind::External
            }
            (None, Some(p)) => {
                p.config.target == Target::Llm && p.config.source == Source::External
            }
            (None, None) => false,
        };
        let a = self.admission.as_mut()?;
        if a.limits.voice_slots == 0 || !voice {
            return None;
        }
        a.voice_source = Some(h);
        Some(())
    }
    /// Host-only. Drop the voice binding when it belongs to this handle.
    /// Returns whether the binding was dropped. An unbound voice slot stays
    /// free until the next voice Trigger binds it.
    pub fn unbind_voice(&mut self, h: Handle) -> bool {
        let Some(a) = self.admission.as_mut() else {
            return false;
        };
        if a.voice_source == Some(h) {
            a.voice_source = None;
            true
        } else {
            false
        }
    }
    /// Host-only. Withdraw the temporary raise only when this handle owns it.
    /// A configuration refresh of another Trigger therefore cannot clear a
    /// raise that belongs to someone else.
    pub fn withdraw_burst(&mut self, h: Handle) -> bool {
        let Some(a) = self.admission.as_mut() else {
            return false;
        };
        if matches!(a.boost, Some((owner, _, _)) if owner == h) {
            a.boost = None;
            true
        } else {
            false
        }
    }
    /// Read-only: the temporary raise currently in force as
    /// `(owner, extra, until_us)`.
    pub fn active_burst(&self) -> Option<(Handle, usize, u64)> {
        // An expired raise owns no live lane and is not reported as active. It
        // stays recorded until a replacement or withdrawal so the admission
        // keeps its existing `Boost` refusal reason for the owner at the
        // spent quota; a new raise may bind over it because it is not live.
        self.admission
            .as_ref()
            .and_then(|a| a.boost.filter(|&(_, _, until)| a.now < until))
    }
    /// Host-only. Change the extra cap of the raise currently recorded for
    /// `h` without moving its fixed `until`. An already expired raise stays
    /// expired (the stored cap is still updated for a later explicit TTL edit).
    /// Returns whether a grant owned by `h` was updated.
    pub fn resize_burst(&mut self, h: Handle, extra: usize) -> bool {
        let Some(a) = self.admission.as_mut() else {
            return false;
        };
        let Some(boost) = a.boost.as_mut() else {
            return false;
        };
        if boost.0 != h
            || extra == 0
            || extra > a.limits.hard_rpm.saturating_sub(a.limits.base_rpm)
        {
            return false;
        }
        boost.1 = extra;
        true
    }
    /// Read-only: the handle bound to the reserved voice lane, if any.
    pub fn voice_binding(&self) -> Option<Handle> {
        self.admission.as_ref().and_then(|a| a.voice_source)
    }
    /// Read-only: why `config`'s budget fields cannot take effect on this
    /// kernel right now, or `None` when they can. `h` is the instance for a
    /// replacement; `now` is the instant a burst lifetime is measured from.
    pub(crate) fn budget_refusal(
        &self,
        config: &TriggerConfig,
        h: Option<Handle>,
        now: u64,
    ) -> Option<&'static str> {
        let budget = &config.limits.budget;
        let wants = budget.rpm_class == RpmClass::Voice || budget.burst.is_some();
        match &self.admission {
            Some(a) => a.budget_refusal(config, h, now),
            None if wants => Some(
                "limits.budget needs kernel.admission: this host has no model quota to raise or reserve",
            ),
            None => None,
        }
    }

    /// Replace the current grant. Setting extra to zero withdraws it.
    pub fn grant_burst(&mut self, h: Handle, extra: usize, until_us: u64) -> Option<()> {
        let s = self.lookup(h)?;
        let model = match (&s.config, &s.schedule) {
            (Some(c), _) => c.target.kind == TargetKind::Llm,
            (None, Some(p)) => p.config.target == Target::Llm,
            (None, None) => false,
        };
        if !model {
            return None;
        }
        let a = self.admission.as_mut()?;
        if extra > a.limits.hard_rpm - a.limits.base_rpm
            || (extra > 0 && until_us <= a.now)
            || a.voice_source == Some(h)
        {
            return None;
        }
        a.boost = (extra > 0).then_some((h, extra, until_us));
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_handles_no_periodic_loads_and_matches_base_capacity() {
        let mut adm = Admission {
            limits: Limits {
                base_rpm: 3,
                hard_rpm: 5,
                voice_rpm: 0,
                concurrency: 2,
                voice_slots: 0,
            },
            now: 100,
            normal: Pool::default(),
            voice: Pool::default(),
            extra: Pool::default(),
            voice_source: None,
            boost: None,
            leases: Vec::new(),
            next_lease: 0,
            charged: 0,
            releases: 0,
            refused: 0,
            refusals: VecDeque::new(),
        };
        adm.normal.starts.push_back(10);
        adm.normal.starts.push_back(20);
        assert!(adm.project(&[], 1, None, None));
        assert!(!adm.project(&[], 2, None, None));
    }

    #[test]
    fn fits_config_refuses_zero_period_without_panicking() {
        let adm = Admission {
            limits: Limits {
                base_rpm: 3,
                hard_rpm: 5,
                voice_rpm: 0,
                concurrency: 2,
                voice_slots: 0,
            },
            now: 0,
            normal: Pool::default(),
            voice: Pool::default(),
            extra: Pool::default(),
            voice_source: None,
            boost: None,
            leases: Vec::new(),
            next_lease: 0,
            charged: 0,
            releases: 0,
            refused: 0,
            refusals: VecDeque::new(),
        };
        let mut cfg = TriggerConfig::default();
        cfg.source.kind = SourceKind::Periodic;
        cfg.source.period_ms = Some(0);
        cfg.target.kind = TargetKind::Llm;
        assert!(!adm.fits_config(&[], &cfg, None, 0));
    }

    #[test]
    fn pool_expire_ignores_clock_behind_recorded_start() {
        let mut pool = Pool::default();
        pool.starts.push_back(100);
        pool.expire(50);
        assert_eq!(pool.starts.len(), 1);
        pool.expire(100 + MINUTE);
        assert!(pool.starts.is_empty());
    }
}
