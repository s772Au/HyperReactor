use super::{Admission, Limits, Pool, Refusal, RefusalNotice, RefusalRecord};
use crate::{
    Handle, Kernel, Target,
    contract::{
        TriggerConfig,
        config::{RpmClass, SourceKind, TargetKind},
    },
    triggers::Source,
};
use std::collections::VecDeque;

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
    pub fn try_acquire_model_lease(
        &mut self,
        owner: Handle,
        now: u64,
    ) -> Result<Option<u64>, Refusal> {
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
        self.admission.as_mut().map_or(Vec::new(), |a| {
            a.refusals.drain(..).map(|notice| notice.record).collect()
        })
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
        if boost.0 != h || extra == 0 || extra > a.limits.hard_rpm.saturating_sub(a.limits.base_rpm)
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
