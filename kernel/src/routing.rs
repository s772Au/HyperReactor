//! Program routing is independent of the platform-specific worker launcher.
use crate::{Kernel, programs::Limits};
use std::sync::Arc;

impl crate::Slot {
    /// Only the next accepted route participates in a cutover. The effective
    /// binding is kept separately for live turns and exclusive ownership.
    pub(crate) fn routes_to(&self, id: u64) -> bool {
        if let Some((config, _)) = &self.pending {
            return self.state != crate::State::Vacant
                && config.target.program.as_ref().is_some_and(|p| p.id == id);
        }
        self.bound_to(id)
    }
}

/// Prepared against a single kernel state. Installing a worker can still
/// fail, but after installation no trigger decision remains outstanding.
pub(crate) struct RoutingPlan {
    to: u64,
    schedules: Vec<usize>,
    contracts: Vec<ContractMove>,
}

struct ContractMove {
    handle: crate::Handle,
    config: Arc<crate::contract::TriggerConfig>,
    version: crate::contract::ConfigVersion,
    plan: crate::triggers::Plan,
}

impl Kernel {
    /// Whether every trigger routed to `from` may move to revision `to`.
    ///
    /// A parked edit determines the next route. Legacy whole-program routes
    /// can be checked before installation. A contract needs an installed
    /// matching entry with compatible rights, version and queue policy.
    pub fn retarget_allowed(&self, from: u64, to: u64, limits: &Limits) -> bool {
        use crate::triggers::{Target, Trigger};
        if from == to || to == crate::entries::KERNEL_ID {
            return false;
        }
        let installed = self.programs.contains_key(&to);
        self.slots
            .iter()
            .filter(|s| s.routes_to(from))
            .all(|s| {
                if let Some(plan) = s.schedule.as_ref() {
                    if !matches!(plan.config.target, Target::Program(id) if id == from)
                        || !limits.rights.contains(s.rights)
                    {
                        return false;
                    }
                    let config = Trigger {
                        target: Target::Program(to),
                        ..plan.config
                    };
                    return (!installed || self.accepts(&config, s.rights))
                        && self
                            .admission
                            .as_ref()
                            .is_none_or(|a| a.fits(&self.slots, config));
                }
                let Some(c) = s.latest_config() else {
                    return false;
                };
                let Ok(rights) = s.replacement_rights(c.target.kind) else {
                    return false;
                };
                let Some(mut next) = c.target.program.clone().filter(|p| p.id == from) else {
                    return false;
                };
                next.id = to;
                let mut config = (**c).clone();
                config.target.program = Some(next);
                s.terminal.is_none() && s.state != crate::State::Draining
                    && s.pending.as_ref().map_or(s.version, |(_, v)| *v).next().is_some()
                    && limits.rights.contains(rights)
                    && self.check_target(&config, rights).is_ok()
            })
    }

    /// Host-only cutover between two installed revisions of one deployment.
    /// Repoint only the program ID of the latest accepted configuration.
    /// Already fired turns keep their original target through drain.
    /// Returns the number of moved triggers, or `None` when `to` is not
    /// installed or a bound trigger does not pass [`Kernel::retarget_allowed`].
    pub fn retarget_program(&mut self, from: u64, to: u64) -> Option<usize> {
        let limits = self.programs.get(&to)?.limits;
        let plan = self.prepare_routes(&[from], to, &limits)?;
        Some(self.commit_routes(plan))
    }

    pub(crate) fn prepare_routes(&mut self, from: &[u64], to: u64, limits: &Limits) -> Option<RoutingPlan> {
        if from.iter().any(|&id| !self.retarget_allowed(id, to, limits)) {
            return None;
        }
        let mut routes = RoutingPlan { to, schedules: Vec::new(), contracts: Vec::new() };
        for index in 0..self.slots.len() {
            let slot = &self.slots[index];
            if !from.iter().any(|&id| slot.routes_to(id)) {
                continue;
            }
            let Some(c) = slot.latest_config() else {
                routes.schedules.push(index);
                continue;
            };
            let mut config = (**c).clone();
            config.target.program.as_mut()?.id = to;
            let handle = crate::Handle {
                kernel: self.id,
                slot: index,
                generation: slot.generation,
            };
            let version = self.latest_version(handle)?.next()?;
            let (config, plan) = self.check_replacement(handle, &Arc::new(config), version, self.clock).ok()?;
            routes.contracts.push(ContractMove { handle, config, version, plan });
        }
        Some(routes)
    }

    pub(crate) fn commit_routes(&mut self, routes: RoutingPlan) -> usize {
        let moved = routes.contracts.len() + routes.schedules.len();
        for edit in routes.contracts {
            self.commit_replacement(edit.handle, edit.config, edit.plan, edit.version, self.clock, true);
        }
        for index in routes.schedules {
            let schedule = self.slots[index].schedule.as_mut().expect("checked legacy route");
            schedule.config.target = crate::triggers::Target::Program(routes.to);
        }
        moved
    }

    /// Effective bindings, including those still draining on this revision.
    pub fn bound_triggers(&self, id: u64) -> usize {
        self.slots.iter().filter(|s| s.bound_to(id)).count()
    }
}
