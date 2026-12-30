//! Install a small set of Triggers before returning control to the caller.

use super::{Host, config::PlannedTrigger};
use crate::{
    Handle, Rights,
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
    /// prefixes remain observable. A named overlap fails before registration.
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
            let kernel = self.kernel();
            let live = self.live_handles();
            for (index, plan) in plans.iter().enumerate() {
                let Some((kind, name)) = named_subscription(&plan.config) else {
                    continue;
                };
                if let Some(&owner) = live.iter().find(|&&h| {
                    kernel.permits(h, Rights::FIRE) && kernel.has_named_subscription(h, kind, name)
                }) {
                    return Err(LiveSubscriber { index, owner });
                }
                if let Some(earlier) = plans[..index]
                    .iter()
                    .position(|peer| subscribes_to(&peer.config, kind, name))
                {
                    return Err(GroupSubscriber { index, earlier });
                }
            }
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
