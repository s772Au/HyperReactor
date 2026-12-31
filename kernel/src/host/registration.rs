//! Install a small set of Triggers before returning control to the caller.

use super::{Host, config::PlannedTrigger};
use crate::{
    Handle, Rights,
    contract::TriggerConfig,
    triggers::{RegisterError, named_subscription, subscribes_to},
};
use std::{collections::HashMap, fmt};

/// Policy at installation time. Neither choice reserves a name against future edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSubscriptions {
    /// Leave ordinary named multicast unchanged.
    Shared,
    /// Check existing, paused and pending subscriptions and the group itself.
    RejectOverlap,
}

/// Indices refer to the supplied slice, even for a subset of a resolved plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRegistrationError {
    LiveSubscriber { index: usize, owner: Handle },
    GroupSubscriber { index: usize, earlier: usize },
    Registration { index: usize, error: RegisterError },
}

impl fmt::Display for GroupRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LiveSubscriber { index, owner } => {
                write!(f, "group member {index} overlaps live subscriber {owner:?}")
            }
            Self::GroupSubscriber { index, earlier } => {
                write!(f, "group member {index} overlaps member {earlier}")
            }
            Self::Registration { index, error } => {
                write!(f, "group member {index} failed registration ({error})")
            }
        }
    }
}

impl std::error::Error for GroupRegistrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Registration { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Positions in the supplied handle slice, counted from zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRetirementError {
    Inactive { index: usize },
    Duplicate { index: usize, earlier: usize },
}

impl fmt::Display for GroupRetirementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inactive { index } => {
                write!(f, "group member {index} is not a live configured instance")
            }
            Self::Duplicate { index, earlier } => {
                write!(f, "group member {index} repeats member {earlier}")
            }
        }
    }
}

impl std::error::Error for GroupRetirementError {}

/// A static install reports positions in the supplied slice, including the
/// grant's position within its declaring plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticGroupError {
    Managed { index: usize },
    InvalidId { index: usize },
    Registration(GroupRegistrationError),
    Grant { index: usize, position: usize, reason: String },
}

impl fmt::Display for StaticGroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Managed { index } => write!(f, "group member {index} requires managed registration"),
            Self::InvalidId { index } => write!(f, "group member {index} has an invalid or duplicate instance id"),
            Self::Registration(error) => error.fmt(f),
            Self::Grant { index, position, reason } => write!(f, "group member {index}, grant {position}: {reason}"),
        }
    }
}

impl std::error::Error for StaticGroupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Registration(error) => Some(error),
            _ => None,
        }
    }
}

impl Host {
    /// Retire an application-owned layer by its exact installation handles.
    ///
    /// Trusted host only. The caller chooses the members. A stale, foreign,
    /// repeated or already terminal instance rejects the list before the first
    /// change. An empty list succeeds. Paused instances are eligible.
    ///
    /// Revokes all rights in reverse slice order without a Host step between
    /// members. Workers can observe cancellation individually. Continue stepping
    /// the Host for normal drain, receipts and resource release. Success does not
    /// guarantee that a slot is reusable yet.
    pub fn retire_group(&mut self, handles: &[Handle]) -> Result<(), GroupRetirementError> {
        let kernel = self.kernel();
        let mut seen = HashMap::new();
        for (index, &h) in handles.iter().enumerate() {
            if kernel
                .lookup(h)
                .is_none_or(|slot| slot.config.is_none() || slot.terminal.is_some())
                || !kernel.can_revoke(None, h, Rights::ALL, |_, _, _| true)
            {
                return Err(GroupRetirementError::Inactive { index });
            }
            if let Some(earlier) = seen.insert(h, index) {
                return Err(GroupRetirementError::Duplicate { index, earlier });
            }
        }

        // The checked generations occupy distinct slots. Retiring one cannot
        // change another's generation or release its slot.
        for &h in handles.iter().rev() {
            let revoked = self
                .kernel_mut()
                .revoke(None, h, Rights::ALL, |_, _, _| true);
            debug_assert!(revoked);
        }
        Ok(())
    }

    /// Check that a shared group follows existing named subscribers and that
    /// overlapping plans run in slice order. Higher schedule priority comes
    /// first, then lower slot. A paused subscriber or an accepted edit that
    /// is still draining counts with its own channel and priority.
    ///
    /// This compares subscription order only. It does not validate slot
    /// availability, reserve names, or predict admission or completion. Call
    /// this immediately before installing with [`GroupSubscriptions::Shared`].
    pub fn check_group_dispatch_order(
        &self,
        plans: &[PlannedTrigger],
    ) -> Result<(), GroupRegistrationError> {
        self.check_group_subscriptions(plans, |plan, slot, peer| {
            let priority = plan.config.schedule.priority;
            let other = peer.schedule.priority;
            priority > other || (priority == other && plan.slot < slot)
        })
    }

    fn check_group_subscriptions(
        &self,
        plans: &[PlannedTrigger],
        conflicts: impl Fn(&PlannedTrigger, usize, &TriggerConfig) -> bool,
    ) -> Result<(), GroupRegistrationError> {
        use GroupRegistrationError::*;
        let kernel = self.kernel();
        let live = self.live_handles();
        for (index, plan) in plans.iter().enumerate() {
            let Some((kind, name)) = named_subscription(&plan.config) else {
                continue;
            };
            let conflict = |slot, peer: &TriggerConfig| {
                subscribes_to(peer, kind, name) && conflicts(plan, slot, peer)
            };
            for &owner in &live {
                if !kernel.permits(owner, Rights::FIRE) {
                    continue;
                }
                let slot = &kernel.slots[owner.slot()];
                // Match the priority to the configuration that owns the name.
                // A parked edit can change either field, or both at once.
                if slot.config.as_deref().is_some_and(|c| conflict(owner.slot(), c))
                    || slot.pending.as_ref().is_some_and(|(c, _)| conflict(owner.slot(), c))
                {
                    return Err(LiveSubscriber { index, owner });
                }
            }
            if let Some(earlier) = plans[..index]
                .iter()
                .position(|peer| conflict(peer.slot, &peer.config))
            {
                return Err(GroupSubscriber { index, earlier });
            }
        }
        Ok(())
    }

    /// Install a self-contained group from a resolved host configuration.
    /// Both ends of every root grant must belong to this call. Names refer
    /// to configuration IDs, including after a slot has been reused.
    ///
    /// Validate the complete grant graph before registration, then apply the
    /// configured operations in order through [`Self::allow_root`]. On failure
    /// withdraw the attempted grants and release only the new registrations.
    /// The lifecycle and saved-prefix caveats of [`Self::register_planned_group`]
    /// still apply. The caller must supply any required static programs.
    pub fn install_static_group(
        &mut self,
        plans: &[PlannedTrigger],
        subscriptions: GroupSubscriptions,
        now: u64,
    ) -> Result<Vec<Handle>, StaticGroupError> {
        use StaticGroupError::*;
        let mut members = HashMap::with_capacity(plans.len());
        for (index, plan) in plans.iter().enumerate() {
            if plan.managed {
                return Err(Managed { index });
            }
            if plan.slot.checked_add(1).is_none_or(|n| plan.id != format!("T{n}"))
                || members.insert(plan.id.as_str(), index).is_some()
            {
                return Err(InvalidId { index });
            }
        }
        let mut grants = Vec::new();
        for (index, plan) in plans.iter().enumerate() {
            for (position, grant) in plan.grants.iter().enumerate() {
                let member = |role: &str, id: &str| {
                    members.get(id).copied().ok_or_else(|| Grant {
                        index,
                        position,
                        reason: format!("configuration grant {role} `{id}` is not registered"),
                    })
                };
                let holder = member("holder", &grant.holder)?;
                let target = member("target", &grant.target)?;
                grants.push((index, position, holder, target, grant.op.as_str()));
            }
        }
        let handles = self.register_planned_group(plans, subscriptions, now).map_err(Registration)?;
        for (i, &(index, position, holder, target, op)) in grants.iter().enumerate() {
            if let Err(error) = self.allow_root(handles[holder], handles[target], op) {
                // A single operation can cover several rights. Include the
                // refused operation in case a preceding right was installed.
                for &(_, _, from, to, right) in grants[..=i].iter().rev() {
                    self.withdraw_root(handles[from], handles[to], right);
                }
                self.rollback_registrations(&handles, now);
                return Err(Grant {
                    index,
                    position,
                    reason: format!("configured grant `{op}` refused: {error}"),
                });
            }
        }
        Ok(handles)
    }

    /// Register a group of ready plans, returning handles in input order.
    ///
    /// No step or event delivery occurs between members. If a member fails,
    /// withdraw just this call's earlier registrations and their admission
    /// bindings. Slot generations, lifecycle records and any saved initial
    /// prefixes remain observable. With [`GroupSubscriptions::RejectOverlap`],
    /// a named overlap fails before registration.
    ///
    /// The caller still owns program readiness and grants, as for
    /// [`Self::register_planned`]. Apply grants only after the group succeeds.
    pub fn register_planned_group(
        &mut self,
        plans: &[PlannedTrigger],
        subscriptions: GroupSubscriptions,
        now: u64,
    ) -> Result<Vec<Handle>, GroupRegistrationError> {
        use GroupRegistrationError::*;
        if subscriptions == GroupSubscriptions::RejectOverlap {
            self.check_group_subscriptions(plans, |_, _, _| true)?;
        }

        let mut handles = Vec::with_capacity(plans.len());
        for (index, plan) in plans.iter().enumerate() {
            match self.register_planned(plan, now) {
                Ok(h) => handles.push(h),
                Err(error) => {
                    self.rollback_registrations(&handles, now);
                    return Err(Registration { index, error });
                }
            }
        }
        Ok(handles)
    }
}
