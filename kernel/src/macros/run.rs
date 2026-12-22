//! Macro invocation: argument binding, step scheduling and failure semantics.
//!
//! An invocation is a small state machine the host drives. `invoke` checks the
//! grant, the lifetime and the arguments and builds the invocation context;
//! `advance` starts every step that is ready; `settle` reports the result of a
//! step the host accepted earlier. Time is always injected, the runner never
//! blocks, and a step is handed to the host at most once.
//!
//! Every step start re-reads the caller's live authority, the grant and the
//! retirement flag, and a step only runs when the caller still holds the bits
//! the step needs. A macro can therefore never widen what its caller may do.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value};

use super::def::{
    CmpOp, DataScope, MacroDef, Predicate, StepBody, ValueTemplate, ValueType,
};
use super::cancel::{Cancel, Token};
use super::grant::{GrantId, GrantStore, Grantor, Principal};
use super::registry::{MacroRef, Published, Registry};
use super::validate::Plan;
use super::{Reject, principal_of};
use crate::contract::perm::Level;
use crate::inference::Effort;
use crate::{Handle, Kernel, Rights, Turn};

/// How long a finished invocation stays in the runner, in microseconds.
pub const RETENTION_US: u64 = 60_000_000;
/// Largest number of finished invocations the runner keeps.
pub const MAX_RETAINED_INVOCATIONS: usize = 256;

/// Identity of one invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InvocationId(u64);

impl InvocationId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Identity of one step handed to the host. The host echoes it in `settle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StepTicket(u64);

impl StepTicket {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Live view of the caller's authority, re-read before every step.
pub trait Authority {
    /// Whether the caller's instance still exists and holds `bits`. With no
    /// bits this is a pure liveness check.
    fn permits(&self, caller: Handle, bits: Rights) -> bool;
}

impl Authority for Kernel {
    fn permits(&self, caller: Handle, bits: Rights) -> bool {
        Kernel::permits(self, caller, bits)
    }
}

/// A target the host resolved for one effect, at this moment.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTarget {
    /// Opaque to the kernel: the host decides what a target reference is.
    pub value: Value,
}

/// Why the caller's arguments were refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgError {
    NotAnObject,
    UnknownParam(String),
    Missing(String),
    Type { param: String, declared: ValueType },
}

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnObject => f.write_str("the arguments must be a JSON object"),
            Self::UnknownParam(name) => write!(f, "unknown parameter `{name}`"),
            Self::Missing(name) => write!(f, "missing required parameter `{name}`"),
            Self::Type { param, declared } => {
                write!(f, "parameter `{param}` is not a {declared:?}")
            }
        }
    }
}

/// What a host did with a step.
#[derive(Clone, Debug, PartialEq)]
pub enum Submission {
    /// The step finished inside the call.
    Done(Value),
    /// The host took the step; report the result with `settle`.
    Accepted,
}

/// Why a host refused or failed a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepError {
    /// The host does not implement this capability.
    Unsupported { capability: &'static str },
    /// No model transport is wired in this task.
    ModelUnavailable,
    /// The host refused the step.
    Rejected { detail: String },
    /// The step ran and failed.
    Failed { detail: String },
    /// The step ran and its outcome is unknown. The runner never replays it.
    Uncertain { detail: String },
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { capability } => write!(f, "the host cannot `{capability}`"),
            Self::ModelUnavailable => f.write_str("no model round is available for this step"),
            Self::Rejected { detail } => write!(f, "the host rejected the step: {detail}"),
            Self::Failed { detail } => write!(f, "the step failed: {detail}"),
            Self::Uncertain { detail } => write!(f, "the step outcome is uncertain: {detail}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TargetRequest {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub op: String,
    /// The target template with `$param` and `$step` substituted. `{"$set": ...}`
    /// nodes are left in place: only the host can resolve a dynamic set.
    pub query: Value,
    pub rights: Rights,
    pub data_scope: DataScope,
    pub cancellation: Token,
}

#[derive(Clone, Debug)]
pub struct EffectRequest {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub op: String,
    pub target: Option<ResolvedTarget>,
    pub args: Value,
    pub resources: Vec<String>,
    pub high_risk: bool,
    pub rights: Rights,
    pub data_scope: DataScope,
    pub cancellation: Token,
}

#[derive(Clone, Debug)]
pub struct ProgramRequest {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub program: String,
    pub function: String,
    pub args: Value,
    /// The declared output name, when the step publishes one.
    pub output: Option<String>,
    pub rights: Rights,
    pub data_scope: DataScope,
    pub cancellation: Token,
}

#[derive(Clone, Debug)]
pub struct SignalRequest {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub route: Value,
    pub payload: Value,
    pub rights: Rights,
    pub cancellation: Token,
}

#[derive(Clone, Debug)]
pub struct ModelRequest {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub prompt: Value,
    pub effort: Effort,
    pub tools: Vec<String>,
    pub inputs: Vec<Value>,
    pub rights: Rights,
    pub data_scope: DataScope,
    pub cancellation: Token,
}

/// Where the steps of a macro are executed. The kernel decides what may run;
/// the host only executes and reports.
pub trait StepHost {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError>;
    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError>;
    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError>;
    /// A model round. No transport is wired in this task, so the default
    /// answer is an explicit error rather than a silent skip.
    fn model(&mut self, _request: ModelRequest) -> Result<Submission, StepError> {
        Err(StepError::ModelUnavailable)
    }
    /// Turn a target template into a concrete reference. `Ok(None)` means there
    /// is nothing to act on this time, and the step is skipped.
    fn resolve_target(&mut self, _request: TargetRequest) -> Result<Option<ResolvedTarget>, StepError> {
        Err(StepError::Unsupported {
            capability: "resolve_target",
        })
    }
}

/// Why a step did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepFailure {
    /// The caller no longer holds what the step needs.
    Denied { missing: super::def::RightsSpec },
    /// The caller's instance is gone.
    CallerGone,
    /// The host refused or failed the step.
    Host(StepError),
    /// A template could not be resolved.
    Unresolved { detail: String },
    /// A predicate could not be evaluated.
    BadPredicate { detail: String },
    /// The return step produced a value of the wrong type.
    BadReturn { declared: ValueType },
    /// The host answered with a value the step's declared output type does
    /// not accept.
    BadOutput { expected: ValueType },
}

/// Why a step was skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// A step it needed did not succeed.
    DependencyFailed { step: String },
    /// The branch that gates it took the other side.
    BranchNotTaken { branch: String },
    /// The host resolved no target for it.
    NoTarget,
    /// The invocation ended before the step started.
    Aborted,
}

/// Which counter ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetKind {
    Steps,
    Effects,
    Programs,
    ModelRounds,
}

/// Why an invocation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Step { step: String, reason: StepFailure },
    /// The return step was skipped, so nothing was delivered.
    Unreachable { step: String, because: String },
    Timeout,
    Budget(BudgetKind),
}

/// Why an invocation was cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    /// The calling round was cancelled.
    CallerCancelled,
    /// The grant the invocation started under was revoked.
    GrantRevoked,
    /// The version was retired.
    Retired,
    /// The host cancelled the invocation.
    Host,
    /// The Ring 0 approval that allowed this high-risk version was withdrawn.
    ApprovalRevoked,
}

/// The result of an invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Returned(Value),
    Failed(Failure),
    Cancelled(CancelReason),
}

/// State of one step.
#[derive(Clone, Debug, PartialEq)]
pub enum StepStatus {
    Pending,
    Running,
    Done(Value),
    Failed(StepFailure),
    Skipped(SkipReason),
    /// The invocation ended while the host still held this step. The host may
    /// still report it; the answer is recorded and changes nothing.
    Cancelled,
}

impl StepStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done(_) | Self::Failed(_) | Self::Skipped(_) | Self::Cancelled
        )
    }
}

/// What one invocation consumed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub steps: u32,
    pub effects: u32,
    pub programs: u32,
    pub model_rounds: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StepRecord {
    pub id: String,
    pub status: StepStatus,
}

/// Everything one invocation did, for auditing.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub started_us: u64,
    pub finished_us: Option<u64>,
    pub steps: Vec<StepRecord>,
    pub counters: Counters,
}

/// What one `advance` or `settle` call changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    /// Steps handed to the host in this call, in dispatch order.
    pub started: Vec<String>,
    /// Steps that reached a terminal state in this call.
    pub finished: Vec<String>,
    /// Set once the invocation has a result.
    pub outcome: Option<Outcome>,
}

#[derive(Debug)]
struct Invocation {
    id: InvocationId,
    def: Arc<MacroDef>,
    plan: Arc<Plan>,
    caller: Handle,
    params: Map<String, Value>,
    started_us: u64,
    deadline_us: u64,
    token: Token,
    grant_token: Token,
    version_token: Token,
    caller_token: Option<Token>,
    host_cancel: Option<CancelReason>,
    statuses: Vec<StepStatus>,
    tickets: HashMap<StepTicket, usize>,
    next_ticket: u64,
    counters: Counters,
    outcome: Option<Outcome>,
    finished_us: Option<u64>,
}

impl Invocation {
    fn cancel_reason(&self) -> Option<CancelReason> {
        if self.grant_token.cancelled() {
            Some(CancelReason::GrantRevoked)
        } else if self.version_token.cancelled() {
            Some(CancelReason::Retired)
        } else if self.caller_token.as_ref().is_some_and(Token::cancelled) {
            Some(CancelReason::CallerCancelled)
        } else if self.host_cancel.is_some() || self.token.cancelled() {
            Some(self.host_cancel.unwrap_or(CancelReason::Host))
        } else {
            None
        }
    }

    fn terminate(&mut self, outcome: Outcome, now: u64) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
            self.finished_us = Some(now);
        }
    }

    /// Steps the invocation can no longer reach are marked, never started.
    fn abort_pending(&mut self) {
        for status in &mut self.statuses {
            if matches!(status, StepStatus::Pending) {
                *status = StepStatus::Skipped(SkipReason::Aborted);
            }
        }
    }

    /// Steps the host still holds are marked as cancelled, and the token the
    /// host received with them is cancelled, so the host can drop them.
    fn cancel_running(&mut self) {
        for status in &mut self.statuses {
            if matches!(status, StepStatus::Running) {
                *status = StepStatus::Cancelled;
            }
        }
        self.token.cancel();
    }

    /// Mark every step whose dependencies failed, or whose branch took the
    /// other side. Repeats until nothing changes.
    fn propagate(&mut self) {
        loop {
            let mut changed = false;
            for index in 0..self.statuses.len() {
                if !matches!(self.statuses[index], StepStatus::Pending) {
                    continue;
                }
                let planned = &self.plan.steps[index];
                let mut skip = None;
                for &dependency in &planned.after {
                    if matches!(
                        self.statuses[dependency],
                        StepStatus::Failed(_) | StepStatus::Skipped(_)
                    ) {
                        skip = Some(SkipReason::DependencyFailed {
                            step: self.plan.steps[dependency].id.clone(),
                        });
                        break;
                    }
                }
                if skip.is_none() {
                    for gate in &planned.gates {
                        match &self.statuses[gate.branch] {
                            StepStatus::Failed(_) | StepStatus::Skipped(_) => {
                                skip = Some(SkipReason::DependencyFailed {
                                    step: self.plan.steps[gate.branch].id.clone(),
                                });
                                break;
                            }
                            StepStatus::Done(value) => {
                                let taken = value.as_bool().unwrap_or(false);
                                if gate.side.is_some_and(|side| side != taken) {
                                    skip = Some(SkipReason::BranchNotTaken {
                                        branch: self.plan.steps[gate.branch].id.clone(),
                                    });
                                    break;
                                }
                            }
                            StepStatus::Pending
                            | StepStatus::Running
                            | StepStatus::Cancelled => {}
                        }
                    }
                }
                if let Some(reason) = skip {
                    self.statuses[index] = StepStatus::Skipped(reason);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The result is decided by the return step: once it failed or was
    /// skipped, nothing else can change the outcome.
    fn check_result(&mut self, now: u64) {
        if self.outcome.is_some() {
            return;
        }
        let index = self.plan.returns;
        let step = self.plan.steps[index].id.clone();
        match &self.statuses[index] {
            StepStatus::Failed(reason) => {
                let reason = reason.clone();
                self.terminate(Outcome::Failed(Failure::Step { step, reason }), now);
            }
            StepStatus::Skipped(reason) => {
                let because = match reason {
                    SkipReason::DependencyFailed { step } => format!("step `{step}` did not succeed"),
                    SkipReason::BranchNotTaken { branch } => {
                        format!("branch `{branch}` took the other side")
                    }
                    SkipReason::NoTarget => "the host resolved no target".to_string(),
                    SkipReason::Aborted => "the invocation ended first".to_string(),
                };
                self.terminate(Outcome::Failed(Failure::Unreachable { step, because }), now);
            }
            StepStatus::Pending
            | StepStatus::Running
            | StepStatus::Done(_)
            | StepStatus::Cancelled => {}
        }
    }

    fn is_ready(&self, index: usize) -> bool {
        if !matches!(self.statuses[index], StepStatus::Pending) {
            return false;
        }
        let planned = &self.plan.steps[index];
        planned
            .after
            .iter()
            .all(|&dependency| matches!(self.statuses[dependency], StepStatus::Done(_)))
            && planned
                .terminal
                .iter()
                .all(|&dependency| self.statuses[dependency].is_terminal())
            && planned
                .gates
                .iter()
                .all(|gate| matches!(self.statuses[gate.branch], StepStatus::Done(_)))
    }

    fn budget_block(&self, index: usize) -> Option<BudgetKind> {
        let budget = &self.def.budget;
        if self.counters.steps >= budget.max_steps {
            return Some(BudgetKind::Steps);
        }
        match &self.def.steps[index].body {
            StepBody::Effect(_) => {
                if self.counters.effects >= self.def.effects.effect_limit(budget) {
                    return Some(BudgetKind::Effects);
                }
            }
            StepBody::Program(_) => {
                if self.counters.programs >= budget.max_program_calls {
                    return Some(BudgetKind::Programs);
                }
            }
            StepBody::Model(_) => {
                if self.counters.model_rounds >= budget.max_model_rounds {
                    return Some(BudgetKind::ModelRounds);
                }
            }
            StepBody::Branch(_) | StepBody::Signal(_) | StepBody::Return(_) => {}
        }
        None
    }

    fn fail_step(&mut self, index: usize, failure: StepFailure, progress: &mut Progress) {
        self.statuses[index] = StepStatus::Failed(failure);
        progress.finished.push(self.plan.steps[index].id.clone());
    }

    fn resolve(&self, template: &ValueTemplate, keep_set: bool) -> Result<Value, String> {
        resolve_value(template.as_value(), &self.params, &self.statuses, &self.plan, keep_set)
    }

    fn evaluate(&self, predicate: &Predicate) -> Result<bool, String> {
        match predicate {
            Predicate::Cmp { op, left, right } => {
                let left = self.resolve(left, false)?;
                let right = self.resolve(right, false)?;
                compare(*op, &left, &right)
            }
            Predicate::Exists { value } => Ok(!self.resolve(value, false)?.is_null()),
            Predicate::And(items) => {
                for item in items {
                    if !self.evaluate(item)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Predicate::Or(items) => {
                for item in items {
                    if self.evaluate(item)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Predicate::Not(inner) => Ok(!self.evaluate(inner)?),
        }
    }

    /// Hand one step to the host, or decide it inside the kernel.
    fn start(
        &mut self,
        authority: &impl Authority,
        host: &mut impl StepHost,
        index: usize,
        now: u64,
        progress: &mut Progress,
    ) -> bool {
        let step = self.def.steps[index].clone();
        let step_id = step.id.clone();
        let ticket = StepTicket(self.next_ticket);
        self.next_ticket += 1;
        self.counters.steps += 1;
        let rights = step.rights.rights();

        match &step.body {
            StepBody::Branch(branch) => {
                match self.evaluate(&branch.predicate) {
                    Ok(taken) => {
                        self.statuses[index] = StepStatus::Done(Value::Bool(taken));
                        progress.finished.push(step_id);
                    }
                    Err(detail) => self.fail_step(index, StepFailure::BadPredicate { detail }, progress),
                }
                true
            }
            StepBody::Return(step) => {
                let value = match self.resolve(&step.value, false) {
                    Ok(value) => value,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                if !self.def.returns.accepts(&value) {
                    self.fail_step(
                        index,
                        StepFailure::BadReturn {
                            declared: self.def.returns,
                        },
                        progress,
                    );
                    return true;
                }
                self.statuses[index] = StepStatus::Done(value.clone());
                progress.finished.push(step_id);
                self.terminate(Outcome::Returned(value), now);
                true
            }
            StepBody::Effect(effect) => {
                let args = match self.resolve(&effect.args, false) {
                    Ok(args) => args,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                let target = match &effect.target {
                    None => None,
                    Some(template) => {
                        let query = match self.resolve(template, true) {
                            Ok(query) => query,
                            Err(detail) => {
                                self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                                return true;
                            }
                        };
                        let request = TargetRequest {
                            invocation: self.id,
                            ticket,
                            step: step_id.clone(),
                            op: effect.op.clone(),
                            query,
                            rights,
                            data_scope: self.def.data_scope.clone(),
                            cancellation: self.token.clone(),
                        };
                        match host.resolve_target(request) {
                            Ok(Some(target)) => Some(target),
                            Ok(None) => {
                                self.statuses[index] = StepStatus::Skipped(SkipReason::NoTarget);
                                progress.finished.push(step_id);
                                return true;
                            }
                            Err(error) => {
                                self.fail_step(index, StepFailure::Host(error), progress);
                                return true;
                            }
                        }
                    }
                };
                // The commit point: nothing is handed to the host unless the
                // caller is still valid and still holds what the step needs.
                if !authority.permits(self.caller, Rights::default()) {
                    self.fail_step(index, StepFailure::CallerGone, progress);
                    return true;
                }
                if !authority.permits(self.caller, rights) {
                    self.fail_step(
                        index,
                        StepFailure::Denied {
                            missing: step.rights.clone(),
                        },
                        progress,
                    );
                    return true;
                }
                self.counters.effects += 1;
                let request = EffectRequest {
                    invocation: self.id,
                    ticket,
                    step: step_id,
                    op: effect.op.clone(),
                    target,
                    args,
                    resources: effect.resources.clone(),
                    high_risk: effect.high_risk,
                    rights,
                    data_scope: self.def.data_scope.clone(),
                    cancellation: self.token.clone(),
                };
                let result = host.effect(request);
                self.submit(index, ticket, result, progress);
                true
            }
            StepBody::Program(program) => {
                let args = match self.resolve(&program.args, false) {
                    Ok(args) => args,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                self.counters.programs += 1;
                let request = ProgramRequest {
                    invocation: self.id,
                    ticket,
                    step: step_id,
                    program: program.program.clone(),
                    function: program.function.clone(),
                    args,
                    output: step.output.as_ref().map(|output| output.name.clone()),
                    rights,
                    data_scope: self.def.data_scope.clone(),
                    cancellation: self.token.clone(),
                };
                let result = host.program(request);
                self.submit(index, ticket, result, progress);
                true
            }
            StepBody::Signal(signal) => {
                let route = match self.resolve(&signal.route, false) {
                    Ok(route) => route,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                let payload = match self.resolve(&signal.payload, false) {
                    Ok(payload) => payload,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                let request = SignalRequest {
                    invocation: self.id,
                    ticket,
                    step: step_id,
                    route,
                    payload,
                    rights,
                    cancellation: self.token.clone(),
                };
                let result = host.signal(request);
                self.submit(index, ticket, result, progress);
                true
            }
            StepBody::Model(model) => {
                let prompt = match self.resolve(&model.prompt, false) {
                    Ok(prompt) => prompt,
                    Err(detail) => {
                        self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                        return true;
                    }
                };
                let mut inputs = Vec::with_capacity(model.inputs.len());
                for input in &model.inputs {
                    match self.resolve(input, false) {
                        Ok(value) => inputs.push(value),
                        Err(detail) => {
                            self.fail_step(index, StepFailure::Unresolved { detail }, progress);
                            return true;
                        }
                    }
                }
                self.counters.model_rounds += 1;
                let request = ModelRequest {
                    invocation: self.id,
                    ticket,
                    step: step_id,
                    prompt,
                    effort: model.effort,
                    tools: model.tools.clone(),
                    inputs,
                    rights,
                    data_scope: self.def.data_scope.clone(),
                    cancellation: self.token.clone(),
                };
                let result = host.model(request);
                self.submit(index, ticket, result, progress);
                true
            }
        }
    }

    /// Record what the host answered. A step is never handed over twice.
    fn submit(
        &mut self,
        index: usize,
        ticket: StepTicket,
        result: Result<Submission, StepError>,
        progress: &mut Progress,
    ) {
        let id = self.plan.steps[index].id.clone();
        progress.started.push(id.clone());
        match result {
            Ok(Submission::Done(value)) => self.record_done(index, value, progress),
            Ok(Submission::Accepted) => {
                self.tickets.insert(ticket, index);
                self.statuses[index] = StepStatus::Running;
            }
            Err(error) => {
                self.statuses[index] = StepStatus::Failed(StepFailure::Host(error));
                progress.finished.push(id);
            }
        }
    }

    /// Record a step result, checking it against the declared output type.
    fn record_done(&mut self, index: usize, value: Value, progress: &mut Progress) {
        let id = self.plan.steps[index].id.clone();
        let declared = self.def.steps[index].output.as_ref().map(|output| output.ty);
        match declared {
            Some(expected) if !expected.accepts(&value) => {
                self.statuses[index] = StepStatus::Failed(StepFailure::BadOutput { expected });
            }
            _ => {
                self.statuses[index] = StepStatus::Done(value);
            }
        }
        progress.finished.push(id);
    }

    fn returned(&self) -> bool {
        matches!(self.outcome, Some(Outcome::Returned(_)))
    }

    /// Start everything that is ready, and decide the result when it can be.
    fn drive(
        &mut self,
        authority: &impl Authority,
        host: &mut impl StepHost,
        now: u64,
    ) -> Progress {
        let mut progress = Progress::default();
        loop {
            if self.outcome.is_some() {
                break;
            }
            if let Some(reason) = self.cancel_reason() {
                self.terminate(Outcome::Cancelled(reason), now);
                break;
            }
            if now >= self.deadline_us {
                self.terminate(Outcome::Failed(Failure::Timeout), now);
                break;
            }
            self.propagate();
            self.check_result(now);
            if self.outcome.is_some() {
                break;
            }
            let ready: Vec<usize> = (0..self.statuses.len())
                .filter(|&index| self.is_ready(index))
                .collect();
            if ready.is_empty() {
                break;
            }
            let mut progressed = false;
            for index in ready {
                // A successful return does not cut the wave short: every step
                // that was ready together with the return step is still handed
                // to the host. Only a failure, a cancellation or a budget stop
                // ends the wave.
                if self.outcome.is_some() && !self.returned() {
                    break;
                }
                if let Some(reason) = self.cancel_reason() {
                    self.terminate(Outcome::Cancelled(reason), now);
                    break;
                }
                if now >= self.deadline_us {
                    self.terminate(Outcome::Failed(Failure::Timeout), now);
                    break;
                }
                if let Some(kind) = self.budget_block(index) {
                    self.terminate(Outcome::Failed(Failure::Budget(kind)), now);
                    break;
                }
                if !authority.permits(self.caller, Rights::default()) {
                    self.fail_step(index, StepFailure::CallerGone, &mut progress);
                    progressed = true;
                    continue;
                }
                let step = &self.def.steps[index];
                // The step runs under the caller's live rights intersected
                // with what the macro declared; a step outside the declared
                // scope is refused even if the caller happens to hold the bit.
                if !self.def.required_rights.covers(&step.rights) {
                    let missing = step.rights.clone();
                    self.fail_step(index, StepFailure::Denied { missing }, &mut progress);
                    progressed = true;
                    continue;
                }
                if !authority.permits(self.caller, step.rights.rights()) {
                    let missing = step.rights.clone();
                    self.fail_step(index, StepFailure::Denied { missing }, &mut progress);
                    progressed = true;
                    continue;
                }
                progressed |= self.start(authority, host, index, now, &mut progress);
            }
            if !progressed {
                break;
            }
        }
        if self.outcome.is_some() {
            self.abort_pending();
            self.cancel_running();
        } else if self
            .statuses
            .iter()
            .all(|status| !matches!(status, StepStatus::Pending | StepStatus::Running))
        {
            self.check_result(now);
            if self.outcome.is_none() {
                self.terminate(
                    Outcome::Failed(Failure::Unreachable {
                        step: self.plan.steps[self.plan.returns].id.clone(),
                        because: "the return step never ran".to_string(),
                    }),
                    now,
                );
            }
        }
        progress.outcome = self.outcome.clone();
        progress
    }
}

fn resolve_value(
    value: &Value,
    params: &Map<String, Value>,
    statuses: &[StepStatus],
    plan: &Plan,
    keep_set: bool,
) -> Result<Value, String> {
    match value {
        Value::Object(map) => {
            let Some((key, inner)) = map.iter().find(|(key, _)| key.starts_with('$')) else {
                let mut out = Map::new();
                for (key, value) in map {
                    out.insert(key.clone(), resolve_value(value, params, statuses, plan, keep_set)?);
                }
                return Ok(Value::Object(out));
            };
            if map.len() != 1 {
                return Err(format!("placeholder `{key}` mixes other keys"));
            }
            let name = || {
                inner
                    .as_str()
                    .ok_or_else(|| format!("placeholder `{key}` takes an id"))
            };
            match key.as_str() {
                "$param" => Ok(params.get(name()?).cloned().unwrap_or(Value::Null)),
                "$step" => {
                    let name = name()?;
                    let index = plan.step(name).ok_or_else(|| format!("unknown step `{name}`"))?;
                    match &statuses[index] {
                        StepStatus::Done(value) => Ok(value.clone()),
                        other => Err(format!("step `{name}` has no result: {other:?}")),
                    }
                }
                "$step.ok" => {
                    let name = name()?;
                    let index = plan.step(name).ok_or_else(|| format!("unknown step `{name}`"))?;
                    Ok(Value::Bool(matches!(statuses[index], StepStatus::Done(_))))
                }
                "$set" => {
                    if !keep_set {
                        return Err("`$set` is only allowed in an effect target".to_string());
                    }
                    let resolved = resolve_value(inner, params, statuses, plan, true)?;
                    let mut out = Map::new();
                    out.insert("$set".to_string(), resolved);
                    Ok(Value::Object(out))
                }
                other => Err(format!("unknown placeholder `{other}`")),
            }
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_value(item, params, statuses, plan, keep_set)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

fn compare(op: CmpOp, left: &Value, right: &Value) -> Result<bool, String> {
    match op {
        CmpOp::Eq => return Ok(left == right),
        CmpOp::Ne => return Ok(left != right),
        CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {}
    }
    let ordering = match (left, right) {
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .zip(b.as_f64())
            .and_then(|(a, b)| a.partial_cmp(&b))
            .ok_or_else(|| format!("`{}` cannot order {left} against {right}", op.as_str()))?,
        (Value::String(a), Value::String(b)) => a.cmp(b),
        _ => {
            return Err(format!(
                "`{}` cannot order {left} against {right}",
                op.as_str()
            ));
        }
    };
    Ok(match op {
        CmpOp::Lt => ordering.is_lt(),
        CmpOp::Le => ordering.is_le(),
        CmpOp::Gt => ordering.is_gt(),
        CmpOp::Ge => ordering.is_ge(),
        CmpOp::Eq | CmpOp::Ne => ordering.is_eq(),
    })
}

/// Bind the caller's arguments to the declared parameters.
fn bind_args(def: &MacroDef, args: Value) -> Result<Map<String, Value>, ArgError> {
    let given = match args {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => return Err(ArgError::NotAnObject),
    };
    let mut out = Map::new();
    let mut given = given;
    for param in &def.params {
        let value = match given.remove(&param.name) {
            Some(value) => {
                if !param.ty.accepts(&value) {
                    return Err(ArgError::Type {
                        param: param.name.clone(),
                        declared: param.ty,
                    });
                }
                value
            }
            None if param.required => return Err(ArgError::Missing(param.name.clone())),
            None => param.default.clone().unwrap_or(Value::Null),
        };
        out.insert(param.name.clone(), value);
    }
    match given.keys().next() {
        Some(unknown) => Err(ArgError::UnknownParam(unknown.clone())),
        None => Ok(out),
    }
}

/// The registry, the grants and the invocations of one kernel.
#[derive(Debug, Default)]
pub struct MacroRunner {
    registry: Registry,
    grants: GrantStore,
    invocations: HashMap<InvocationId, Invocation>,
    next_invocation: u64,
}

impl MacroRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// P08: controlled restore of published definitions. No live invocation is
    /// serialized; callers restore the registry/grants and advanced invocation id.
    pub fn registry_mut(&mut self) -> &mut Registry {
        &mut self.registry
    }

    pub fn next_invocation(&self) -> u64 { self.next_invocation }

    pub fn restore_next_invocation(&mut self, next: u64) { self.next_invocation = self.next_invocation.max(next); }

    pub fn grants(&self) -> &GrantStore {
        &self.grants
    }

    /// The grant store, for host-side maintenance such as taking back every
    /// grant of an instance that was destroyed.
    pub fn grants_mut(&mut self) -> &mut GrantStore {
        &mut self.grants
    }

    /// Publish one immutable version. See `Registry::publish`.
    pub fn publish(
        &mut self,
        caller: Option<&Turn>,
        def: MacroDef,
        now: u64,
    ) -> Result<(), Reject> {
        self.registry.publish(caller, def, now)
    }

    /// Publish one version as the trusted host, approving a high-risk scope.
    /// There is no caller parameter, so no Trigger round can reach this.
    pub fn publish_approved(&mut self, def: MacroDef, now: u64) -> Result<(), Reject> {
        self.registry.publish_approved(def, now)
    }

    /// Authorize a Ring 0 Trigger to approve a high-risk scope. Host only:
    /// this method takes no caller.
    pub fn set_approver(&mut self, principal: Principal, enabled: bool) -> bool {
        self.registry.set_approver(principal, enabled)
    }

    /// Take one version out of service and cancel its invocations.
    pub fn retire(
        &mut self,
        caller: Option<&Turn>,
        id: &str,
        version: u32,
        now: u64,
    ) -> Result<(), Reject> {
        self.registry.retire(caller, &self.grants, id, version, now)
    }

    pub fn get(&self, id: &str, version: u32) -> Option<&Published> {
        self.registry.get(id, version)
    }

    /// The versions this caller may see.
    pub fn list_visible(&self, caller: Option<&Turn>) -> Vec<MacroRef> {
        self.registry.list_visible(caller, &self.grants)
    }

    /// Grant one level on one macro version. The issuer is the host or a
    /// Trigger that holds the management level above it.
    pub fn grant(
        &mut self,
        issuer: Option<&Turn>,
        holder: Principal,
        id: &str,
        version: u32,
        level: Level,
        now: u64,
    ) -> Result<GrantId, Reject> {
        let Some(entry) = self.registry.get(id, version) else {
            return Err(Reject::UnknownMacro {
                id: id.to_string(),
                version,
            });
        };
        if entry.is_retired() {
            return Err(Reject::Retired {
                id: id.to_string(),
                version,
            });
        }
        if entry.is_approval_revoked() {
            return Err(Reject::ApprovalRevoked {
                id: id.to_string(),
                version,
            });
        }
        let grantor = match issuer {
            None => Grantor::host(),
            Some(turn) => Grantor::trigger(turn.source(), principal_of(Some(turn)).1),
        };
        self.grants
            .grant(grantor, holder, id, version, level, &self.registry, now)
            .map_err(Reject::Grant)
    }

    /// Revoke one grant and everything issued under it.
    pub fn revoke(&mut self, issuer: Option<&Turn>, grant: GrantId) -> Result<Vec<GrantId>, Reject> {
        let principal = principal_of(issuer).0;
        self.grants.revoke(principal, grant).map_err(Reject::Grant)
    }

    /// Start one invocation.
    ///
    /// The caller needs a live `use` grant on this exact version. The grant,
    /// the version and the calling round are bound into one cancellation
    /// token, so revoking the grant, retiring the version or cancelling the
    /// round cancels the invocation at its next step.
    pub fn invoke(
        &mut self,
        caller: &Turn,
        id: &str,
        version: u32,
        args: Value,
        now: u64,
    ) -> Result<InvocationId, Reject> {
        if caller.cancelled() {
            return Err(Reject::CallerCancelled);
        }
        let Some(entry) = self.registry.get(id, version) else {
            return Err(Reject::UnknownMacro {
                id: id.to_string(),
                version,
            });
        };
        if entry.is_retired() {
            return Err(Reject::Retired {
                id: id.to_string(),
                version,
            });
        }
        if entry.is_approval_revoked() {
            return Err(Reject::ApprovalRevoked {
                id: id.to_string(),
                version,
            });
        }
        let holder = Principal::Trigger(caller.source());
        let Some(grant) = self.grants.check_use(holder, id, version) else {
            return Err(Reject::NotGranted {
                id: id.to_string(),
                version,
            });
        };
        let grant_token = grant.token();
        let params = bind_args(&entry.def, args).map_err(Reject::BadArgs)?;
        let entry = self.registry.admit(id, version, now)?;
        let def = entry.def.clone();
        let plan = entry.plan.clone();
        let version_token = entry.token();

        let mut parents = vec![grant_token.clone(), version_token.clone()];
        let caller_token = caller.cancellation();
        if let Some(token) = &caller_token {
            parents.push(token.clone());
        }
        let token = <Token as Cancel>::linked(parents);

        self.next_invocation = self.next_invocation.saturating_add(1);
        let invocation = InvocationId(self.next_invocation);
        let statuses = vec![StepStatus::Pending; def.steps.len()];
        let deadline_us = now.saturating_add(def.budget.max_wall_ms.saturating_mul(1_000));
        self.invocations.insert(
            invocation,
            Invocation {
                id: invocation,
                def,
                plan,
                caller: caller.source(),
                params,
                started_us: now,
                deadline_us,
                token,
                grant_token,
                version_token,
                caller_token,
                host_cancel: None,
                statuses,
                tickets: HashMap::new(),
                next_ticket: 1,
                counters: Counters::default(),
                outcome: None,
                finished_us: None,
            },
        );
        // Keep the retained set bounded, oldest finished invocations first.
        self.reap(now);
        Ok(invocation)
    }

    /// Start every step that is ready. Safe to call again at any time: a step
    /// is handed to the host at most once.
    pub fn advance(
        &mut self,
        authority: &impl Authority,
        host: &mut impl StepHost,
        id: InvocationId,
        now: u64,
    ) -> Result<Progress, Reject> {
        let invocation = self
            .invocations
            .get_mut(&id)
            .ok_or(Reject::UnknownInvocation(id))?;
        Ok(invocation.drive(authority, host, now))
    }

    /// Report the result of a step the host accepted. The outcome of an
    /// invocation that already ended is not changed.
    pub fn settle(
        &mut self,
        authority: &impl Authority,
        host: &mut impl StepHost,
        id: InvocationId,
        ticket: StepTicket,
        result: Result<Value, StepError>,
        now: u64,
    ) -> Result<Progress, Reject> {
        let invocation = self
            .invocations
            .get_mut(&id)
            .ok_or(Reject::UnknownInvocation(id))?;
        let Some(&index) = invocation.tickets.get(&ticket) else {
            return Err(Reject::UnknownTicket(ticket));
        };
        // A step the invocation already cancelled may still answer; the
        // answer is recorded and changes nothing.
        if !matches!(
            invocation.statuses[index],
            StepStatus::Running | StepStatus::Cancelled
        ) {
            return Err(Reject::AlreadySettled(ticket));
        }
        let mut recorded = Progress::default();
        match result {
            Ok(value) => invocation.record_done(index, value, &mut recorded),
            Err(error) => {
                invocation.statuses[index] = StepStatus::Failed(StepFailure::Host(error));
                recorded.finished.push(invocation.plan.steps[index].id.clone());
            }
        }
        let mut driven = invocation.drive(authority, host, now);
        recorded.finished.append(&mut driven.finished);
        driven.finished = recorded.finished;
        Ok(driven)
    }

    /// Cancel one invocation. Steps already handed to the host are not taken
    /// back; the host handles them under the cancellation token it received.
    pub fn cancel(&mut self, id: InvocationId, reason: CancelReason, now: u64) -> Result<(), Reject> {
        let invocation = self
            .invocations
            .get_mut(&id)
            .ok_or(Reject::UnknownInvocation(id))?;
        invocation.host_cancel = Some(reason);
        invocation.terminate(Outcome::Cancelled(reason), now);
        invocation.abort_pending();
        invocation.cancel_running();
        Ok(())
    }

    /// Drop finished invocations that are past the retention window, then the
    /// oldest finished ones while more than `MAX_RETAINED_INVOCATIONS` are
    /// kept. An invocation that is still running is never dropped, whatever
    /// its age.
    pub fn reap(&mut self, now: u64) -> usize {
        let expired: Vec<InvocationId> = self
            .invocations
            .iter()
            .filter(|(_, invocation)| {
                invocation
                    .finished_us
                    .is_some_and(|finished| now.saturating_sub(finished) >= RETENTION_US)
            })
            .map(|(id, _)| *id)
            .collect();
        let mut dropped = expired.len();
        for id in &expired {
            self.invocations.remove(id);
        }
        let excess = self.invocations.len().saturating_sub(MAX_RETAINED_INVOCATIONS);
        if excess > 0 {
            let mut finished: Vec<(InvocationId, u64)> = self
                .invocations
                .iter()
                .filter_map(|(id, invocation)| invocation.finished_us.map(|at| (*id, at)))
                .collect();
            finished.sort_by_key(|(id, at)| (*at, *id));
            for (id, _) in finished.into_iter().take(excess) {
                self.invocations.remove(&id);
                dropped += 1;
            }
        }
        dropped
    }

    pub fn outcome(&self, id: InvocationId) -> Option<&Outcome> {
        self.invocations.get(&id).and_then(|invocation| invocation.outcome.as_ref())
    }

    pub fn report(&self, id: InvocationId) -> Option<Report> {
        let invocation = self.invocations.get(&id)?;
        Some(Report {
            started_us: invocation.started_us,
            finished_us: invocation.finished_us,
            steps: invocation
                .statuses
                .iter()
                .enumerate()
                .map(|(index, status)| StepRecord {
                    id: invocation.plan.steps[index].id.clone(),
                    status: status.clone(),
                })
                .collect(),
            counters: invocation.counters,
        })
    }

    /// Whether the invocation has a result and nothing is still running.
    pub fn is_settled(&self, id: InvocationId) -> Option<bool> {
        let invocation = self.invocations.get(&id)?;
        Some(
            invocation.outcome.is_some()
                && !invocation
                    .statuses
                    .iter()
                    .any(|status| matches!(status, StepStatus::Running)),
        )
    }

    /// The host may sleep on external events only if they cover all
    /// running steps and there is no local successor to start.
    pub(crate) fn waiting_for_steps(&self, id: InvocationId, count: usize) -> bool {
        let Some(inv) = self.invocations.get(&id) else {
            return false;
        };
        if inv.outcome.is_some() || inv.cancel_reason().is_some() {
            return false;
        }
        let mut running = 0;
        for (index, status) in inv.statuses.iter().enumerate() {
            if matches!(status, StepStatus::Running) {
                running += 1;
            } else if inv.is_ready(index) {
                return false;
            }
        }
        running == count
    }

    /// Every invocation, in creation order.
    pub fn invocations(&self) -> Vec<InvocationId> {
        let mut ids: Vec<InvocationId> = self.invocations.keys().copied().collect();
        ids.sort();
        ids
    }
}
