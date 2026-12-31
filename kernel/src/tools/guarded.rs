//! Final checks run on the trusted, serialized device path, never on a model
//! round trip. A guard can submit only the already reserved action.
use super::{Action, Error, Job, Status, Ticket};
use crate::contract::config::GuardSpec;
use crate::{Handle, Kernel, Rights, entries::Builtin};
use std::collections::VecDeque;
use std::sync::Arc;

/// One host-installed callback that combines every declared check for a
/// method, in declaration order. The kernel never accepts it as a substitute
/// for another declaration.
pub type GuardCallback = Arc<dyn Fn(&Action, Permit<'_>) + Send + Sync>;

/// The result of one side-effect-free declarative guard evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Every condition held; the remaining checks (if any) may run.
    Allow,
    /// A check did not hold. The text is reported as the refusal reason.
    Deny(String),
    /// The check ran out of its allowed time. Also a refusal, never a hold.
    TimedOut(String),
}
/// A trusted in-process program guard. It receives the final action only and
/// mutates only state it owns; it cannot submit or replace the action.
pub type GuardFn = Arc<dyn Fn(&Action) -> GuardVerdict + Send + Sync>;

#[derive(Clone)]
struct InstalledGuard {
    specs: Vec<GuardSpec>,
    version: u64,
    rights: Rights,
    guard: GuardCallback,
}

#[derive(Clone, Default)]
pub(crate) struct Guards {
    /// Legacy whole-method callback installed directly by a trusted host.
    /// It never overrides declarations: when a method has declared checks,
    /// only the installed declaration set below can run it.
    manual: Vec<(Builtin, GuardCallback)>,
    /// All declared checks for a method, already composed by the host, with
    /// the exact declaration list and authority snapshot they implement.
    declared: Vec<(Builtin, InstalledGuard)>,
    /// Bounded final-guard refusal reasons, by ticket. Hosts read them right
    /// after dispatch to put a concrete reason on the observable rejection.
    rejected: VecDeque<(Ticket, String)>,
}

impl Guards {
    fn get(&self, method: Builtin) -> Option<&GuardCallback> {
        self.manual
            .iter()
            .find(|(m, _)| *m == method)
            .map(|(_, g)| g)
    }
    fn declared(&self, method: Builtin) -> Option<&InstalledGuard> {
        self.declared
            .iter()
            .find(|(m, _)| *m == method)
            .map(|(_, g)| g)
    }
    pub(super) fn has(&self, method: Builtin) -> bool {
        self.get(method).is_some() || self.declared(method).is_some()
    }
    fn reject(&mut self, ticket: Ticket, reason: String) {
        const LIMIT: usize = 64;
        if self.rejected.len() == LIMIT {
            self.rejected.pop_front();
        }
        self.rejected.push_back((ticket, reason));
    }
}

fn required_declarations(specs: &[(Builtin, GuardSpec)]) -> Vec<(Builtin, Vec<GuardSpec>)> {
    Builtin::ALL
        .iter()
        .filter_map(|&method| {
            let list: Vec<GuardSpec> = specs
                .iter()
                .filter(|(m, _)| *m == method)
                .map(|(_, spec)| spec.clone())
                .collect();
            (!list.is_empty()).then_some((method, list))
        })
        .collect()
}

/// Non-cloneable and scoped to this callback. Dropping it vetoes the action.
pub struct Permit<'a> {
    submit: &'a mut dyn FnMut() -> bool,
    reason: &'a mut Option<String>,
}
impl Permit<'_> {
    /// True if submitted successfully or started. Does not wait for completion.
    pub fn submit(self) -> bool {
        (self.submit)()
    }
    /// Veto the action and report why. Consumes the permit: a rejected check
    /// can never also submit.
    pub fn reject(self, reason: impl Into<String>) {
        let reason = reason.into();
        *self.reason = Some(if reason.trim().is_empty() {
            "final guard vetoed the action without a reason".to_owned()
        } else {
            reason
        });
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Submission {
    /// Synchronous action completed, no further device work outstanding.
    Complete,
    /// Nothing outstanding. Failure does not advance the success watermark.
    Failed,
    /// Device has started. The host must call job_done after cleanup.
    InFlight,
}

impl Kernel {
    /// Trusted host only. Bind a legacy whole-method guard callback. It is
    /// only used for methods with no declared `validity.guards`; declarative
    /// guards must be installed with the declaration set below.
    pub fn set_guard(
        &mut self,
        h: Handle,
        method: Builtin,
        guard: impl Fn(&Action, Permit<'_>) + Send + Sync + 'static,
    ) -> bool {
        if !self
            .lookup(h)
            .is_some_and(|s| s.active == 0 && s.rights.contains(method.rights()))
        {
            return false;
        }
        let guards = &mut self.slots[h.slot].guards.manual;
        guards.retain(|(m, _)| *m != method);
        guards.push((method, Arc::new(guard)));
        true
    }

    /// Whether the declarations effective for `h` have a complete, current
    /// installation. Trusted host synchronization skips unchanged bindings.
    pub fn declared_guards_current(&self, h: Handle) -> bool {
        let Some(slot) = self.lookup(h) else {
            return false;
        };
        let required = required_declarations(&slot.guard_specs);
        if slot.guards.declared.len() != required.len() {
            return false;
        }
        required.iter().all(|(method, specs)| {
            slot.guards.declared(*method).is_some_and(|installed| {
                installed.specs == *specs
                    && installed.version == slot.version.get()
                    && installed.rights == slot.rights
            })
        })
    }

    /// Install exactly the callbacks the effective `validity.guards`
    /// declarations require. Each entry carries the same method's complete
    /// declaration list in order; every declared check is mandatory. A
    /// callback installed for an older declaration list can never authorize
    /// an action. Refreshing metadata/callbacks for the same list is safe
    /// while a round is in flight; changing the declaration list is refused
    /// until the source has drained (the contract classes all guard fields as
    /// drain-only).
    pub fn install_declared_guards(
        &mut self,
        h: Handle,
        guards: Vec<(Builtin, Vec<GuardSpec>, GuardCallback)>,
    ) -> bool {
        let Some(slot) = self.lookup(h) else {
            return false;
        };
        let required = required_declarations(&slot.guard_specs);
        if guards.len() != required.len() {
            return false;
        }
        let version = slot.version.get();
        let rights = slot.rights;
        let active = slot.active;
        let mut install = Vec::with_capacity(guards.len());
        for (method, specs, guard) in guards {
            let Some((_, wanted)) = required.iter().find(|(m, _)| *m == method) else {
                return false;
            };
            if *wanted != specs
                || install
                    .iter()
                    .any(|(m, _): &(Builtin, InstalledGuard)| *m == method)
            {
                return false;
            }
            install.push((
                method,
                InstalledGuard {
                    specs,
                    version,
                    rights,
                    guard,
                },
            ));
        }
        let same = self.slots[h.slot].guards.declared.len() == install.len()
            && install.iter().all(|(method, next)| {
                self.slots[h.slot]
                    .guards
                    .declared(*method)
                    .is_some_and(|old| old.specs == next.specs)
            });
        if active != 0 && !same {
            return false;
        }
        self.slots[h.slot].guards.declared = install;
        true
    }

    /// Look up the final guard callback effective for `h` and `method`.
    /// Declared checks must be installed for the exact current declaration
    /// list, configuration version and source-rights snapshot. A delegated
    /// caller (`role = Some(...)`) gets the same mandatory semantics; its
    /// absence or any stale piece fails closed with a reason naming it.
    fn active_guard_for(
        &self,
        h: Handle,
        method: Builtin,
        role: Option<&str>,
    ) -> Result<Option<GuardCallback>, String> {
        let Some(slot) = self.lookup(h) else {
            return Err(match role {
                Some(role) => format!(
                    "{role} is no longer a live Trigger, so its declared `{}` guard cannot authorize this delegated action",
                    method.name()
                ),
                None => format!(
                    "guard authority for `{}` is no longer a live Trigger",
                    method.name()
                ),
            });
        };
        let required: Vec<GuardSpec> = slot
            .guard_specs
            .iter()
            .filter(|(m, _)| *m == method)
            .map(|(_, spec)| spec.clone())
            .collect();
        if !required.is_empty() {
            let version = slot.version.get();
            let rights = slot.rights;
            if let Some(installed) = slot.guards.declared(method).filter(|installed| {
                installed.specs == required
                    && installed.version == version
                    && installed.rights == rights
            }) {
                return Ok(Some(Arc::clone(&installed.guard)));
            }
            let subject = match role {
                Some(role) => format!("{role}'s "),
                None => String::new(),
            };
            return Err(match slot.guards.declared(method) {
                Some(old) if old.specs != required => format!(
                    "stale guard binding for {subject}`{}`: the effective declarations changed and the installed callback does not cover every required check (configuration version {version})",
                    method.name()
                ),
                Some(old) if old.version != version => format!(
                    "version mismatch for the {subject}guard binding on `{}`: installed for configuration version {} but the effective configuration is version {version}",
                    method.name(),
                    old.version
                ),
                Some(_) => format!(
                    "guard authority changed for {subject}`{}`: the source's rights are no longer those the declared guards were installed under",
                    method.name()
                ),
                None => format!(
                    "declared guard for {subject}`{}` is not installed; every declared check must have a host callback",
                    method.name()
                ),
            });
        }
        Ok(slot.guards.get(method).cloned())
    }
    /// The concrete reason the final guard refused this call, when dispatch
    /// settled it as `ConditionFailed` without reaching the device bridge.
    pub fn guard_refusal(&self, stream: super::Stream, call: u32) -> Option<&str> {
        self.slots
            .iter()
            .flat_map(|s| s.guards.rejected.iter().rev())
            .find(|(ticket, _)| ticket.0 == stream && ticket.1 == call)
            .map(|(_, reason)| reason.as_str())
    }

    /// Call when ready to start the actual effect. Drain until None, including
    /// after vetoes. The adapter must submit inline, never enqueue for later.
    /// Both callbacks are trusted and must not block or unwind.
    pub fn dispatch_next(
        &mut self,
        mut clock: impl FnMut() -> u64,
        adapter: impl FnOnce(&Kernel, &Job, u64) -> Submission,
    ) -> Result<Option<(Ticket, Status)>, Error> {
        let reserved = clock();
        let Some(mut job) = self.reserve(reserved, true)? else {
            return Ok(None);
        };
        let ticket = job.ticket;
        let method = job.action.builtin();
        // Any/track rounds carry the authenticated caller that delegated the
        // click. Its effective declaration set is a second final authority,
        // alongside the job source, evaluated on the resolved final Action.
        let guard_authority = self
            .tools
            .rounds
            .iter()
            .find(|round| round.stream == ticket.0)
            .and_then(|round| round.guard_authority);
        let mut started = None;
        let mut rejected = Status::ConditionFailed;
        let mut refusal = None;
        let mut last = reserved;
        let mut adapter = Some(adapter);
        let visual = self.tools.get(ticket.0)?.visual.take();
        let track = self.tools.get(ticket.0)?.track.take();
        let any = self.tools.get(ticket.0)?.any.take();
        let lease = any.as_ref().and_then(|r| r.reserve(reserved));
        if let Some(l) = &lease {
            job.action = match job.action {
                Action::ClickObject { .. } => Action::ClickObject {
                    object: l.candidate.id.object,
                },
                _ => {
                    let (x, y) = l.candidate.center();
                    Action::Click { x, y }
                }
            };
        }
        let hit = track.as_ref().and_then(|t| t.resolve(reserved));
        if let Some(d) = hit {
            let (x, y) = d.physical;
            job.action = Action::Click { x, y };
        }
        let mut submit = || {
            let now = clock();
            if now < last || !self.valid_job_at(ticket, now) {
                rejected = if self.valid_job(ticket) {
                    Status::Stale
                } else {
                    Status::Denied
                };
                return false;
            }
            last = now;
            if visual.as_ref().is_some_and(|check| !check(now)) {
                return false;
            }
            let mut start = |until| {
                if visual.is_some() || track.is_some() || any.is_some() {
                    last = clock();
                    if last < now || last > until || !self.valid_job_at(ticket, last) {
                        rejected = Status::Stale;
                        return false;
                    }
                }
                let result = adapter.take().expect("one permit")(self, &job, last);
                started = Some((last, result));
                result != Submission::Failed
            };
            if let (Some(request), Some(lease)) = (&any, &lease) {
                return request.submit(lease, now, start).unwrap_or(false);
            }
            match (&track, hit) {
                (Some(t), Some(d)) => t.submit(self, d, now, start).unwrap_or(false),
                (Some(_), None) => false,
                (None, _) => start(u64::MAX),
            }
        };
        if (track.is_none() || hit.is_some()) && (any.is_none() || lease.is_some()) {
            let source_guard = self.active_guard_for(job.source, method, None);
            let authority_guard = match guard_authority {
                None => Ok(None),
                Some(authority) => match self.lookup(authority) {
                    None => Err(format!(
                        "the delegating caller is no longer a live Trigger, so its declared `{}` guard cannot authorize this delegated action",
                        method.name()
                    )),
                    Some(caller) if !caller.rights.contains(Rights::VIEW | Rights::HID) => {
                        Err(format!(
                            "the delegating caller no longer holds the view and hid rights required to authorize the final `{}` check",
                            method.name()
                        ))
                    }
                    Some(_) => self.active_guard_for(authority, method, Some("delegating caller")),
                },
            };
            let mut checks: Vec<(String, GuardCallback)> = Vec::new();
            let mut binding_error = None;
            match source_guard {
                Ok(Some(guard)) => checks.push(("source".to_owned(), guard)),
                Ok(None) => {}
                Err(reason) => binding_error = Some(reason),
            }
            if binding_error.is_none() {
                match authority_guard {
                    Ok(Some(guard)) => checks.push(("delegating caller".to_owned(), guard)),
                    Ok(None) => {}
                    Err(reason) => binding_error = Some(reason),
                }
            }
            let fallback = |role: &str| {
                if role == "source" {
                    format!(
                        "final guard for `{}` did not grant permission",
                        method.name()
                    )
                } else {
                    format!(
                        "final guard for `{}` on the {role} did not grant permission",
                        method.name()
                    )
                }
            };
            if let Some(reason) = binding_error {
                refusal = Some(reason);
            } else if checks.is_empty() {
                submit();
            } else if checks.len() == 1 {
                let (role, guard) = &checks[0];
                let mut why = None;
                {
                    let permit = Permit {
                        submit: &mut submit,
                        reason: &mut why,
                    };
                    guard(&job.action, permit);
                }
                if started.is_none() && rejected == Status::ConditionFailed {
                    refusal = Some(why.unwrap_or_else(|| fallback(role)));
                }
            } else {
                // The source's guards and the delegating caller's guards are
                // all mandatory conditions. Give each callback a staged
                // permit that only records approval; no adapter submission can
                // happen until every authority has granted.
                let mut stopped = None;
                for (role, guard) in &checks {
                    let mut approved = false;
                    let mut why = None;
                    {
                        let mut stage = || {
                            approved = true;
                            true
                        };
                        let permit = Permit {
                            submit: &mut stage,
                            reason: &mut why,
                        };
                        guard(&job.action, permit);
                    }
                    if !approved {
                        stopped = Some(why.unwrap_or_else(|| fallback(role)));
                        break;
                    }
                }
                if let Some(reason) = stopped {
                    refusal = Some(reason);
                } else {
                    // All mandatory authorities approved; the real permit is
                    // still revalidated inside submit() before the adapter.
                    submit();
                }
            }
        }
        // No kernel mutation can interleave between acquisition and submission.
        let finished = clock().max(last);
        let round = self.tools.get(ticket.0)?;
        let status = match started {
            Some((at, outcome)) => {
                round.lease = lease.map(Box::new);
                round.action.get_or_insert(at);
                if outcome == Submission::InFlight {
                    round.advance(finished)?;
                    Status::Running
                } else {
                    let ok = outcome == Submission::Complete;
                    self.job_done(ticket, ok, finished)?;
                    if ok { Status::Success } else { Status::Failed }
                }
            }
            None => {
                let i = round
                    .calls
                    .iter()
                    .position(|c| c.id == ticket.1)
                    .ok_or(Error::Unknown)?;
                round.advance(finished)?;
                round.calls[i].state = rejected;
                round.failed |= 1u128 << i;
                self.tools.release(ticket);
                rejected
            }
        };
        if started.is_none() && rejected == Status::Stale {
            self.tools.stale_effects = self.tools.stale_effects.saturating_add(1);
        }
        if started.is_none() && rejected == Status::ConditionFailed {
            let detail = refusal.unwrap_or_else(|| {
                format!(
                    "final guard for `{}` did not grant permission",
                    method.name()
                )
            });
            self.slots[job.source.slot].guards.reject(ticket, detail);
        }
        Ok(Some((ticket, status)))
    }
}

