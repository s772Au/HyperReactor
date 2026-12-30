//! Install a small set of Triggers before returning control to the caller.

use super::{Host, config::PlannedTrigger};
use crate::{
    Handle, Rights,
    triggers::{RegisterError, named_subscription, subscribes_to},
};
use std::fmt;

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

impl Host {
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
