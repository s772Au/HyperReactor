//! Host-owned lifecycle and explicit operator disposition for AnyMatching tasks.
//!
//! The dynamic target ledger lives in one `TargetSet` owned by `ToolState`. This
//! module is the only production driver of its non-reservation lifecycle:
//! every host pass refreshes accepted observations and sweeps expired leases,
//! candidate publication refreshes immediately, and task confirmation/release
//! and quarantine resolution require a host-local operator capability.
//! The host never auto-confirms a successful click: consumed members keep
//! blocking the logical task until its owner explicitly confirms or releases it.

use super::Host;
use crate::obs::EventKind;
use crate::targets::{Disposition, IdleRelease, LedgerStats, QuarantinedMember, Resolution, TaskKey};
use serde_json::{Value, json};
use std::sync::Arc;

/// A host-local operator capability for AnyMatching task disposition.
///
/// It can only be minted by [`Host::authorize_any_task_operator`] and is
/// accepted only by that same `Host`. A clone keeps the capability; revoking
/// or dropping the host invalidates every copy. It is trusted embedding state,
/// not model-visible input and not part of checkpoint recovery.
#[derive(Clone)]
pub struct AnyTaskOperator {
    grant: Arc<AnyOperatorGrant>,
}

struct AnyOperatorGrant {
    actor: String,
}

impl AnyTaskOperator {
    /// Stable host-assigned actor label used on operator lifecycle events.
    pub fn actor(&self) -> &str {
        &self.grant.actor
    }
}

impl PartialEq for AnyTaskOperator {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.grant, &other.grant)
    }
}

impl Eq for AnyTaskOperator {}

impl std::fmt::Debug for AnyTaskOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyTaskOperator")
            .field("actor", &self.actor())
            .finish()
    }
}

/// What an authorized operator disposition actually changed in the ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnyTaskDecision {
    /// The logical task was confirmed; its consumed entries were released.
    Confirmed { consumed: usize },
    /// The whole idle task key was released; these entries were dropped.
    Released { consumed: usize, quarantined: usize },
    /// One quarantined member was classified by the operator.
    QuarantineResolved { resolution: Resolution },
}

/// Why an explicit AnyMatching disposition was refused. Refusals change nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnyTaskRefusal {
    /// The capability was not minted by this host, was revoked, or is forged.
    Unauthorized,
    /// The actor label is not a bounded ASCII audit token.
    InvalidActor,
    /// No any-click has created the shared dynamic set on this host.
    NoActiveSet,
    /// A reservation for the key is still in flight; releasing it now could
    /// let a later effect share a key with newly reselected work.
    InFlight,
    /// The key still has a quarantined member; resolve it or release the task.
    Quarantined,
    /// Confirmation needs consumed entries and no undecided member.
    NothingToConfirm,
    /// Release needs consumed or quarantined entries and no live reservation.
    NothingToRelease,
    /// The requested member is not quarantined under this task key.
    NotQuarantined,
}

fn audit_actor(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 96
        && actor.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'
                )
        })
}

impl Host {
    /// Mint a host-local operator capability for AnyMatching task lifecycle
    /// decisions. `actor` must be a bounded ASCII audit token (at most 96 bytes).
    /// Only trusted host embedding code calls this; no model tool is registered.
    pub fn authorize_any_task_operator(
        &mut self,
        actor: &str,
    ) -> Result<AnyTaskOperator, AnyTaskRefusal> {
        if !audit_actor(actor) {
            return Err(AnyTaskRefusal::InvalidActor);
        }
        let operator = AnyTaskOperator {
            grant: Arc::new(AnyOperatorGrant {
                actor: actor.to_owned(),
            }),
        };
        self.any_operators.push(operator.clone());
        Ok(operator)
    }

    /// Revoke one previously minted operator capability. Returns whether this
    /// host had issued that exact capability. Clones of it stop working.
    pub fn revoke_any_task_operator(&mut self, operator: &AnyTaskOperator) -> bool {
        let before = self.any_operators.len();
        self.any_operators
            .retain(|issued| !Arc::ptr_eq(&issued.grant, &operator.grant));
        self.any_operators.len() != before
    }

    fn any_operator_authorized(&self, operator: &AnyTaskOperator) -> bool {
        self.any_operators
            .iter()
            .any(|issued| Arc::ptr_eq(&issued.grant, &operator.grant))
    }

    fn any_lifecycle_set(&self) -> Option<Arc<crate::targets::TargetSet>> {
        self.tools.any_lifecycle_set()
    }

    /// Read-only ledger statistics for one logical AnyMatching task. Zero with
    /// `last_active_us: None` also describes a key with no retained record.
    /// `held` is the current-scene reservation count (reserve capacity view);
    /// use [`Host::any_task_in_flight`] for the all-scene operator gate count.
    pub fn any_task_stats(&self, task: TaskKey) -> LedgerStats {
        self.any_lifecycle_set()
            .map_or_else(LedgerStats::default, |set| set.ledger_stats(task))
    }

    /// Recorded live AnyMatching reservations for one task across every scene,
    /// including old-scene reservations retained after a scene switch/seal
    /// until their receipt or timeout settles as `Stale`. Operator `confirm` /
    /// `release` gates and operator HTTP `stats.held` use this count; core
    /// [`Host::any_task_stats`] keeps its `held` field current-scene only.
    /// Read-only: mutating operator calls apply expiry first under the ledger
    /// lock before gating.
    pub fn any_task_in_flight(&self, task: TaskKey) -> usize {
        self.any_lifecycle_set().map_or(0, |set| set.held_any(task))
    }

    /// Quarantined members of one logical task, oldest first. Fails closed:
    /// pending entries remain until an explicit authorized resolution/release.
    pub fn any_task_quarantined(&self, task: TaskKey) -> Vec<QuarantinedMember> {
        self.any_lifecycle_set()
            .map_or_else(Vec::new, |set| set.quarantined(task))
    }

    /// Every quarantined member and its task key across the shared set, ordered
    /// by task, entry time and identity. Bounded by the set ledger limits.
    pub fn any_quarantined(&self) -> Vec<(TaskKey, QuarantinedMember)> {
        self.tools.any_quarantine_entries()
    }

    /// Confirm a logical task only after the operator has verified its effects.
    /// This releases the key (including its consumed identities), so a later
    /// invocation naming the same key starts a new logical task. It is never
    /// called automatically for a successful stream. Refused `InFlight` first
    /// while a reservation for the key is live in any scene (old-scene
    /// reservations retained after switch/seal still count); otherwise
    /// `Quarantined` while any member is quarantined.
    pub fn any_task_confirm(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let prior = set.ledger_stats(task);
        let confirmed = set.confirm_task(task, now);
        // Expiry runs before confirmation inside the ledger lock. Publish any
        // quarantine transition it queued before the operator-level outcome.
        self.drain_any_quarantine_events(now);
        if confirmed {
            let consumed = prior.consumed;
            self.bus.emit(
                now,
                EventKind::Other("tool.task_confirmed".to_owned()),
                None,
                None,
                json!({
                    "actor": operator.actor(),
                    "task_scope": task.scope,
                    "task_id": task.id,
                    "consumed": consumed,
                }),
            );
            return Ok(AnyTaskDecision::Confirmed { consumed });
        }
        let after = set.ledger_stats(task);
        Err(if set.held_any(task) > 0 {
            AnyTaskRefusal::InFlight
        } else if after.quarantined > 0 {
            AnyTaskRefusal::Quarantined
        } else {
            AnyTaskRefusal::NothingToConfirm
        })
    }

    /// Release an operator-confirmed-as-void task key: clears consumed and
    /// quarantined members. Fails closed while any reservation for the key is
    /// still in flight in any scene (including old-scene reservations retained
    /// after switch/seal); timeouts are applied first. Releasing never replays an
    /// effect and unlike confirmation it does not claim the effect happened.
    pub fn any_task_release(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let released = set.release_task_if_idle(task, now);
        // `release_task_if_idle` applies expiry first under its lock. A lease
        // that timed out on this very call is announced as quarantined before
        // the whole-key release event reports that it absorbed that entry.
        self.drain_any_quarantine_events(now);
        match released {
            IdleRelease::Released {
                consumed,
                quarantined,
            } => {
                self.bus.emit(
                    now,
                    EventKind::Other("tool.task_released".to_owned()),
                    None,
                    None,
                    json!({
                        "actor": operator.actor(),
                        "task_scope": task.scope,
                        "task_id": task.id,
                        "consumed": consumed,
                        "quarantined": quarantined,
                    }),
                );
                Ok(AnyTaskDecision::Released {
                    consumed,
                    quarantined,
                })
            }
            IdleRelease::InFlight => Err(AnyTaskRefusal::InFlight),
            IdleRelease::Empty => Err(AnyTaskRefusal::NothingToRelease),
        }
    }

    /// Explicitly resolve one quarantined member after the operator has checked
    /// whether its uncertain effect happened. `Consumed` keeps the member
    /// deduplicated; `Released` permits a later explicit invocation to select it
    /// again. Neither path automatically retries or replays the effect.
    pub fn any_task_resolve_quarantine(
        &mut self,
        operator: &AnyTaskOperator,
        task: TaskKey,
        member: crate::tracking::Identity,
        resolution: Resolution,
        now: u64,
    ) -> Result<AnyTaskDecision, AnyTaskRefusal> {
        if !self.any_operator_authorized(operator) {
            return Err(AnyTaskRefusal::Unauthorized);
        }
        let Some(set) = self.any_lifecycle_set() else {
            return Err(AnyTaskRefusal::NoActiveSet);
        };
        let (outcome, previous) = set.resolve_quarantine_host(task, member, resolution, now);
        // Publish a timeout that this call observed first (if any), then the
        // explicit decision. `previous` is captured under the same ledger lock,
        // so reason/since_us are complete even for that just-expired entry.
        self.drain_any_quarantine_events(now);
        if !matches!(outcome, Disposition::Consumed | Disposition::Released) {
            return Err(AnyTaskRefusal::NotQuarantined);
        }
        let Some(prior) = previous else {
            return Err(AnyTaskRefusal::NotQuarantined);
        };
        let data = json!({
            "actor": operator.actor(),
            "task_scope": task.scope,
            "task_id": task.id,
            "member_namespace": member.namespace,
            "member_object": member.object,
            "member_generation": member.generation,
            "resolution": resolution.name(),
            "quarantine_reason": prior.reason.name(),
            "since_us": prior.since_us,
        });
        self.bus.emit(
            now,
            EventKind::Other("tool.quarantine_resolved".to_owned()),
            None,
            None,
            data,
        );
        Ok(AnyTaskDecision::QuarantineResolved { resolution })
    }

    /// Host pass: refresh the accepted observation and apply due expiry/reap on
    /// the one dynamic ledger, then publish only newly queued quarantine
    /// transitions. No-op until some any-click has created that ledger; never
    /// creates a second one. Steady-state cost is independent of resident Q.
    pub(crate) fn advance_any_lifecycle(&mut self, now: u64) {
        if let Some(set) = self.any_lifecycle_set() {
            // `refresh` already applies `expire(now)` under the ledger lock; the
            // explicit sweep keeps the public transition observation visible.
            let _ = set.refresh(now);
            let _ = set.sweep(now);
        }
        self.drain_any_quarantine_events(now);
    }

    /// Earliest AnyMatching lease/task-TTL deadline, for `Host::next_wake_us`.
    pub(crate) fn any_lifecycle_wake_us(&self, now: u64) -> Option<u64> {
        self.tools.next_any_wake_us(now)
    }

    /// Publish every quarantine transition queued since the previous drain and
    /// remove only those notices from the ledger. Cost is O(new notices), never
    /// O(resident Q²) or even O(Q); existing entries produce no repeat events.
    pub(crate) fn drain_any_quarantine_events(&mut self, now: u64) {
        let notices = self.tools.take_any_quarantine_notices();
        for (task, member) in notices {
            let data: Value = json!({
                "task_scope": task.scope,
                "task_id": task.id,
                "member_namespace": member.id.namespace,
                "member_object": member.id.object,
                "member_generation": member.id.generation,
                "quarantine_reason": member.reason.name(),
                "since_us": member.since_us,
            });
            self.bus.emit(
                now,
                EventKind::Other("tool.quarantined".to_owned()),
                None,
                None,
                data,
            );
        }
    }
}

#[cfg(test)]
mod capacity_host_tests {
    use super::*;
    use crate::host::{HostDeps, ManualClock, config::HostConfig, testing::RecordingDevice};
    use crate::roi::Roi;
    use crate::targets::{LedgerLimits, Scene};
    use crate::tracking::Identity;
    use std::collections::HashSet;

    fn quarantine_events(host: &Host) -> Vec<Value> {
        host.bus()
            .snapshot(0)
            .into_iter()
            .filter_map(|event| {
                (event.kind == EventKind::Other("tool.quarantined".to_owned()))
                    .then_some(event.data)
            })
            .collect()
    }

    /// Host-level full-capacity guard: seed every legal task/member slot
    /// (64×64=4096), then verify one Host pass publishes each entry exactly
    /// once, repeated passes add no duplicate or scan noise, and resident
    /// quarantine offers no wake. This is correctness at max Q, not a
    /// wall-clock performance benchmark; O(K) drain is a code-structure property.
    #[test]
    fn host_publishes_exactly_full_capacity_4096_quarantine_notices_once_without_wake() {
        let mut config = HostConfig::default();
        config.observability.bus_capacity = 16_384;
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        let now = 1_000_000u64;
        deps.clock = Arc::new(ManualClock::new(now));
        let mut host = Host::new(config, deps);
        let region = Roi::new(0, 0, 800, 600).expect("test viewport");
        let set = host.tools_mut().any_set(region, 2_000_000);
        let scene = Scene {
            namespace: 1,
            epoch: 1,
        };
        let limits = LedgerLimits::new(2_000_000, 60_000_000);
        assert_eq!((limits.task_limit, limits.quarantine_limit), (64, 64));
        let total = limits.task_limit * limits.quarantine_limit;
        for task_index in 0..limits.task_limit {
            let task = TaskKey {
                scope: 21,
                id: task_index as u64,
            };
            for member_index in 0..limits.quarantine_limit {
                assert!(
                    set.seed_quarantine_for_test(
                        task,
                        Identity {
                            namespace: 1,
                            object: member_index as u64 + 1,
                            generation: 1,
                        },
                        scene,
                        now + task_index as u64,
                    ),
                    "legal slot task {task_index} member {member_index} enters quarantine",
                );
            }
        }
        assert_eq!(host.any_quarantined().len(), total, "Q is exactly the 4096 ledger capacity");
        assert!(quarantine_events(&host).is_empty(), "seeding only queues; the Host has not drained");
        assert_eq!(host.any_lifecycle_wake_us(now), None, "quarantine has no timeout wake");

        host.drain_any_quarantine_events(now);
        let events = quarantine_events(&host);
        assert_eq!(events.len(), total, "one tool.quarantined per queued entry");
        let unique: HashSet<(u64, u64)> = events
            .iter()
            .map(|event| {
                (
                    event["task_id"].as_u64().expect("task id"),
                    event["member_object"].as_u64().expect("member object"),
                )
            })
            .collect();
        assert_eq!(unique.len(), total, "no task/member announcement is duplicated or omitted");
        assert!(events
            .iter()
            .all(|event| event["quarantine_reason"] == json!("uncertain")));
        assert_eq!(host.any_quarantined().len(), total, "all announced entries remain queryable");

        for step in 1..=8u64 {
            host.advance_any_lifecycle(now + step);
            assert_eq!(
                quarantine_events(&host).len(),
                total,
                "steady Host pass {step} does not re-announce resident quarantine",
            );
        }
        assert_eq!(host.any_quarantined().len(), total);
        assert_eq!(host.any_lifecycle_wake_us(now + 8), None);
        assert_eq!(set.next_deadline_us(now + 8), None);
    }
}
