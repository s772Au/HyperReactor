//! A program owns the total execution limit. Each source owns a bounded event lane.
use crate::{
    Handle, Kernel, Rights, State, Turn,
    contract::config::Policy as ContractPolicy,
    triggers::{Target, Trigger},
};
use std::{collections::VecDeque, num::NonZeroUsize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Ordered,
    Latest,
    Parallel,
    /// The invocation needs the whole program instance to itself: it runs only
    /// when nothing else is in flight, and while it waits or runs no other
    /// lane may dequeue.
    Exclusive,
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub concurrency: NonZeroUsize,
    pub pending_per_trigger: NonZeroUsize,
    pub default: Policy,
    pub rights: Rights,
}

#[derive(Debug)]
pub struct Invocation {
    pub turn: Turn,
    /// Opaque host-owned event reference, not a frame copy.
    pub event: u64,
}
pub(crate) struct Program {
    pub(crate) limits: Limits,
    pub(crate) entries: Vec<(String, crate::entries::Entry)>,
    /// Host-assigned version of this revision. `target.program.version` pins
    /// it; a mismatch is refused when the Trigger is checked and before every
    /// round is fired. `install_program` defaults it to 1.
    pub(crate) version: u64,
    pub(crate) dedicated: bool,
    pub(crate) managed_roi: bool,
    pending: VecDeque<Invocation>,
    running: Vec<(Handle, u64, Target, Policy)>,
}

use crate::entries::Access;
impl Program {
    fn default_for(&self, t: Target) -> Policy {
        match t {
            Target::Function(f) => self.entries[f.index].1.default,
            _ => self.limits.default,
        }
    }
    fn access(&self, t: Target) -> Access {
        match t {
            Target::Function(f) => self.entries[f.index].1.access,
            _ => Access::Concurrent(self.limits.concurrency),
        }
    }
}

/// The event queue policy of one source slot. A contract slot takes it from
/// `target.policy`; `exclusive` keeps the events of the source serial, which
/// is the closest legacy discipline.
fn lane_policy(slot: &crate::Slot, program: &Program, target: Target) -> Option<Policy> {
    match (&slot.config, &slot.schedule) {
        (Some(c), _) => Some(match c.target.policy {
            ContractPolicy::Inherit => program.default_for(target),
            ContractPolicy::Latest => Policy::Latest,
            ContractPolicy::Ordered => Policy::Ordered,
            ContractPolicy::Exclusive => Policy::Exclusive,
            ContractPolicy::Parallel => Policy::Parallel,
        }),
        (None, Some(p)) => Some(p.config.policy.unwrap_or(program.default_for(target))),
        (None, None) => None,
    }
}

impl Kernel {
    /// Install before binding triggers. Revision IDs are immutable within this kernel.
    pub fn install_program(&mut self, id: u64, limits: Limits) -> bool {
        if self.programs.contains_key(&id) || self.slots.iter().any(|s| s.bound_to(id)) {
            return false;
        }
        self.programs.insert(
            id,
            Program {
                limits,
                entries: Vec::new(),
                version: 1,
                dedicated: false,
                managed_roi: false,
                pending: VecDeque::new(),
                running: Vec::new(),
            },
        );
        true
    }

    /// Install a program revision with the host-declared version a
    /// `target.program.version` pin is matched against.
    pub fn install_program_versioned(&mut self, id: u64, version: u64, limits: Limits) -> bool {
        if !self.install_program(id, limits) {
            return false;
        }
        if let Some(program) = self.programs.get_mut(&id) {
            program.version = version;
        }
        true
    }

    /// Host-only: the program behind an installed revision is now at
    /// `version`. A Trigger pinning another version is refused before its next
    /// round starts; rounds already fired keep their turn and its target.
    pub fn set_program_version(&mut self, id: u64, version: u64) -> bool {
        self.programs.get_mut(&id).map(|program| program.version = version).is_some()
    }

    /// Read-only: the host-assigned version of an installed program revision.
    pub fn program_version(&self, id: u64) -> Option<u64> {
        self.programs.get(&id).map(|program| program.version)
    }

    pub(crate) fn accepts(&self, t: &Trigger, r: Rights) -> bool {
        let Some(id) = t.target.program_id() else {
            return t.policy.is_none();
        };
        match self.programs.get(&id) {
            Some(p) if !p.dedicated && p.limits.rights.contains(r) => match t.target {
                Target::Function(f) => {
                    f.kernel == self.id
                        && p.entries
                            .get(f.index)
                            .is_some_and(|(_, entry)| entry.rights.contains(r))
                }
                Target::Program(_) => id != crate::entries::KERNEL_ID && p.entries.is_empty(),
                Target::Kernel(b) => r.contains(b.rights()),
                Target::Llm | Target::Macro { .. } => false,
            },
            Some(_) => false,
            None => matches!(t.target, Target::Program(_)) && t.policy.is_none(), // legacy host-driven targets
        }
    }
    pub(crate) fn can_execute(&self, t: &Turn) -> bool {
        if t.source.kernel != self.id || t.cancelled() {
            return false;
        }
        let Some(id) = t.target.program_id() else {
            return true;
        };
        self.programs
            .get(&id)
            .is_none_or(|p| {
                p.running.iter().any(|&(h, seq, target, _)| {
                    h == t.source && seq == t.sequence && target == t.target
                })
            })
    }
    pub(crate) fn return_permit(&mut self, t: &Turn) {
        if let Some(id) = t.target.program_id()
            && let Some(p) = self.programs.get_mut(&id)
        {
            p.running.retain(|&(_, seq, _, _)| seq != t.sequence);
        }
    }

    /// A request needing a reply cannot wait behind its own exclusive permit.
    pub(crate) fn self_wait(&self, caller: &Turn, to: Handle) -> bool {
        let Some(id) = caller.target.program_id() else {
            return false;
        };
        let Some(p) = self.programs.get(&id) else {
            return false;
        };
        let Some(slot) = self.lookup(to) else {
            return false;
        };
        let Some(target) = (match (&slot.config, &slot.schedule) {
            (Some(c), _) => self.target_of(c),
            (None, Some(plan)) => Some(plan.config.target),
            (None, None) => None,
        }) else {
            return false;
        };
        if target.program_id() != Some(id) || !self.can_execute(caller) {
            return false;
        }
        let Some(policy) = lane_policy(slot, p, target) else {
            return false;
        };
        let caller_policy = lane_policy(&self.slots[caller.source.slot], p, caller.target);
        p.limits.concurrency.get() == 1
            || p.access(caller.target) == Access::Exclusive
            || p.access(target) == Access::Exclusive
            || caller_policy == Some(Policy::Exclusive)
            || policy == Policy::Exclusive
            || (target == caller.target
                && matches!(p.access(target),Access::Concurrent(n) if n.get()==1))
            || (caller.source() == to
                && policy != Policy::Parallel)
    }

    /// Returns the superseded event for recycling. On full queues return the original
    /// invocation to the host for backpressure. The host must retry or fail its turn.
    #[expect(
        clippy::result_large_err,
        reason = "Return the original invocation for retry without allocating on a saturated lane"
    )]
    pub fn enqueue_program(&mut self, item: Invocation) -> Result<Option<u64>, Invocation> {
        let t = &item.turn;
        let Some(id) = t.target.program_id() else {
            return Err(item);
        };
        let Some(p) = self.programs.get_mut(&id) else {
            return Err(item);
        };
        if t.source.kernel != self.id
            || p.running.iter().any(|&(h, seq, target, _)| {
                h == t.source && seq == t.sequence && target == t.target
            })
        {
            return Err(item);
        }
        let Some(policy) = lane_policy(&self.slots[t.source.slot], p, t.target) else {
            return Err(item);
        };
        let mut barrier = None;
        let old = if policy == Policy::Latest {
            p.pending
                .iter()
                .position(|i| i.turn.source == t.source && i.turn.grace == t.grace)
                .and_then(|i| {
                    if p.access(t.target) == Access::Exclusive {
                        barrier = Some(i);
                    }
                    p.pending.remove(i)
                })
        } else {
            if p.pending
                .iter()
                .filter(|i| i.turn.source == t.source)
                .count()
                >= p.limits.pending_per_trigger.get()
            {
                return Err(item);
            }
            None
        };
        if let Some(i) = barrier {
            p.pending.insert(i, item);
        } else {
            p.pending.push_back(item);
        }
        Ok(old.map(|i| {
            self.fail(i.turn);
            i.event
        }))
    }

    /// Host-side correlation for adopted rounds. An event reference is
    /// opaque bookkeeping and never authorizes a dequeue.
    pub fn pending_invocation(&self, program: u64, source: Handle, event: u64) -> bool {
        self.programs.get(&program).is_some_and(|p| {
            p.pending.iter().any(|i| i.turn.source == source && i.event == event)
        })
    }

    /// Revalidate on dequeue. Cancelled event references are returned for recycling.
    pub fn next_program(
        &mut self,
        id: u64,
        now: u64,
        mut cancelled: impl FnMut(u64),
    ) -> Option<Invocation> {
        let mut idx = 0;
        loop {
            let p = self.programs.get_mut(&id)?;
            let t = &p.pending.get(idx)?.turn;
            let s = &self.slots[t.source.slot];
            let expired = match (&s.config, &s.schedule) {
                (Some(c), _) => c.limits.expires_at_us.is_some_and(|e| now >= e),
                (None, Some(plan)) => now >= plan.config.expires_us,
                (None, None) => true,
            };
            let state = if t.grace {
                State::InGrace
            } else {
                State::Running
            };
            if t.cancelled()
                || s.state != state
                || !s.rights.contains(Rights::FIRE)
                || expired
            {
                let stale = p.pending.remove(idx)?;
                self.fail(stale.turn);
                cancelled(stale.event);
                continue;
            }
            if p.running.len() >= p.limits.concurrency.get() {
                return None;
            }
            // A waiting writer or an exclusive lane is a barrier. Later calls
            // cannot overtake it, and a running exclusive lane blocks every
            // other lane, including lanes that would otherwise run in parallel.
            if p.running.iter().any(|&(_, _, target, policy)| {
                p.access(target) == Access::Exclusive || policy == Policy::Exclusive
            }) {
                return None;
            }
            match p.access(t.target) {
                Access::Exclusive if idx != 0 || !p.running.is_empty() => return None,
                Access::Concurrent(n)
                    if p.running
                        .iter()
                        .filter(|(_, _, target, _)| *target == t.target)
                        .count()
                        >= n.get() =>
                {
                    idx += 1;
                    continue;
                }
                _ => {}
            }
            let policy = lane_policy(s, p, t.target)?;
            // An exclusive lane needs the whole instance to itself and must
            // be the oldest pending invocation of the program.
            if policy == Policy::Exclusive && (idx != 0 || !p.running.is_empty()) {
                return None;
            }
            if policy != Policy::Parallel && p.running.iter().any(|&(h, _, _, _)| h == t.source) {
                idx += 1;
                continue;
            }
            let run = p.pending.remove(idx)?;
            p.running
                .push((run.turn.source, run.turn.sequence, run.turn.target, policy));
            return Some(run);
        }
    }

    /// Host-only. Fail every queued invocation of a revision that will no
    /// longer be dispatched, for example after its worker exited. Returns the
    /// number of dropped invocations and reports each event for recycling.
    /// In-flight invocations are not touched.
    pub fn drain_program(&mut self, id: u64, mut dropped: impl FnMut(u64)) -> usize {
        let Some(p) = self.programs.get_mut(&id) else {
            return 0;
        };
        let queue = std::mem::take(&mut p.pending);
        let count = queue.len();
        for item in queue {
            self.fail(item.turn);
            dropped(item.event);
        }
        count
    }
}

/// Cooperative, per-trigger cancellation for in-process and shared workers.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(std::sync::Arc<CancelState>);
#[derive(Debug, Default)]
struct CancelState {
    revoked: std::sync::atomic::AtomicBool,
    parents: Vec<Cancellation>,
}
impl Cancellation {
    pub(super) fn linked(parents: impl Iterator<Item = Self>) -> Self {
        Self(std::sync::Arc::new(CancelState {
            revoked: Default::default(),
            parents: parents.collect(),
        }))
    }
    pub(super) fn cancel(&self) {
        self.0
            .revoked
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn cancelled(&self) -> bool {
        self.0.revoked.load(std::sync::atomic::Ordering::Acquire)
            || self.0.parents.iter().any(Self::cancelled)
    }
}
impl Turn {
    pub fn cancellation(&self) -> Option<Cancellation> {
        self.cancellation.clone()
    }
    pub fn cancelled(&self) -> bool {
        self.grant.as_ref().is_some_and(Cancellation::cancelled)
            || self
                .cancellation
                .as_ref()
                .is_some_and(Cancellation::cancelled)
    }
}
