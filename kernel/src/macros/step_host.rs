//! The macro step executor: a `StepHost` that commits every step at the moment
//! the scheduler hands it over.
//!
//! Program and signal steps go straight to the kernel, under the calling
//! round: `Kernel::call` for a named function, so the caller's own call grant
//! decides, and `Kernel::signal_with` for a payload, so the kernel writes the
//! sender. Effects, model rounds and target resolution are delegated to three
//! small interfaces the host implements later: [`EffectSink`], [`ModelStep`]
//! and [`TargetResolver`].
//!
//! What the executor guarantees, and nothing more:
//!
//! * a step is committed under the caller's live rights intersected with what
//!   the macro declared;
//! * an effect is submitted once and never again, and an uncertain outcome is
//!   never replayed;
//! * a cancelled invocation hands nothing further out, and the rounds it
//!   already started are cancelled with it;
//! * a step acts under the macro's data scope intersected with the scope the
//!   host declared for the calling round.
//!
//! Safety adjudication, freshness, final validation and device receipts are the
//! `EffectSink` implementer's.
//!
//! The scheduler needs a live `Authority` view of the kernel while the executor
//! needs to write to it, and two borrows of one kernel cannot express that. The
//! executor therefore lends the kernel out through a [`KernelCell`] for as long
//! as it is bound to one: see [`StepExecutor::bind`].
//!
//! Owned by task T-RESTORE-A. See `docs/MACROS.md`, section "宿主接线".

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::sync::{Arc, Mutex, TryLockError};

use serde_json::{Value, json};

use super::Reject;
use super::cancel::{Cancel, Token};
use super::def::{DataScope, MacroDef, StepBody, ValueType};
use super::run::{
    Authority, EffectRequest, InvocationId, MacroRunner, ModelRequest, ProgramRequest, Progress,
    ResolvedTarget, SignalRequest, StepError, StepHost, StepTicket, Submission, TargetRequest,
};
use crate::inference::Effort;
use crate::signals::{CallArgs, Poll, Reply};
use crate::{Handle, Kernel, Rights, Turn};

/// The kernel is lent out already.
///
/// A [`KernelCell`] is not reentrant: a second borrow is answered with this
/// error at once instead of being waited for, so a callback that runs inside a
/// kernel call cannot deadlock on the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lent;

impl std::fmt::Display for Lent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the kernel is already lent out")
    }
}

impl std::error::Error for Lent {}

/// The one `&mut Kernel` an executor works on, lent out one caller at a time.
///
/// The scheduler asks the kernel for the caller's live rights (`Authority`)
/// between two steps, and the executor writes to the kernel inside a step. A
/// cell makes both possible without two borrows of one kernel: whoever holds a
/// clone gets exclusive access for the duration of one closure and nothing
/// longer. The lock is never held while an [`EffectSink`], a [`ModelStep`] or a
/// [`TargetResolver`] runs, so any of them may use a cell as well.
///
/// The host's `allow_routes` and `admit_rounds` callbacks are the exception:
/// the kernel calls them inside `Kernel::call` and `Kernel::signal_with`, with
/// the kernel lent out. They must not borrow the cell; if they do, the borrow
/// is refused with [`Lent`] and the step fails.
#[derive(Clone)]
pub struct KernelCell<'k>(Arc<Mutex<&'k mut Kernel>>);

impl<'k> KernelCell<'k> {
    /// Lend out one kernel.
    pub fn new(kernel: &'k mut Kernel) -> Self {
        Self(Arc::new(Mutex::new(kernel)))
    }

    /// Run `f` with exclusive access to the kernel, or answer `Err(Lent)`
    /// when the kernel is lent out already.
    pub fn with<R>(&self, f: impl FnOnce(&mut Kernel) -> R) -> Result<R, Lent> {
        let mut guard = match self.0.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(Lent),
        };
        Ok(f(&mut guard))
    }

    /// Run `f` with shared access to the kernel, or answer `Err(Lent)` when
    /// the kernel is lent out already.
    pub fn read<R>(&self, f: impl FnOnce(&Kernel) -> R) -> Result<R, Lent> {
        let guard = match self.0.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(Lent),
        };
        Ok(f(&guard))
    }
}

impl Authority for KernelCell<'_> {
    fn permits(&self, caller: Handle, bits: Rights) -> bool {
        // A kernel that is lent out can vouch for nothing.
        self.read(|kernel| kernel.permits(caller, bits))
            .unwrap_or(false)
    }
}

/// The data scope a step may act under: what the macro declared intersected
/// with what the calling round may touch.
///
/// The intersection is a whitelist. An empty list of services or origins
/// allows none of them, an origin either side denies stays denied, `read_only`
/// holds when either side asks for it, and the byte ceiling is the smaller of
/// the two.
pub fn intersect_scope(declared: &DataScope, caller: &DataScope) -> DataScope {
    let mut denied_origins: Vec<String> =
        Vec::with_capacity(declared.denied_origins.len() + caller.denied_origins.len());
    for origin in declared
        .denied_origins
        .iter()
        .chain(caller.denied_origins.iter())
    {
        if !denied_origins.contains(origin) {
            denied_origins.push(origin.clone());
        }
    }
    DataScope {
        services: declared
            .services
            .iter()
            .filter(|service| caller.services.contains(service))
            .cloned()
            .collect(),
        origins: declared
            .origins
            .iter()
            .filter(|origin| caller.origins.contains(origin) && !denied_origins.contains(origin))
            .cloned()
            .collect(),
        denied_origins,
        read_only: declared.read_only || caller.read_only,
        max_bytes: match (declared.max_bytes, caller.max_bytes) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        },
    }
}

/// Whether `scope` stays inside `limit`: no service or origin beyond it, every
/// origin `limit` denies is denied, read-only when `limit` is, and no larger
/// byte ceiling.
pub fn scope_within(scope: &DataScope, limit: &DataScope) -> bool {
    scope
        .services
        .iter()
        .all(|service| limit.services.contains(service))
        && scope
            .origins
            .iter()
            .all(|origin| limit.origins.contains(origin))
        && limit
            .denied_origins
            .iter()
            .all(|origin| scope.denied_origins.contains(origin))
        && (!limit.read_only || scope.read_only)
        && match (scope.max_bytes, limit.max_bytes) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(used), Some(limit)) => used <= limit,
        }
}

/// What a device bridge reports about one effect it accepted.
#[derive(Clone, Debug, PartialEq)]
pub enum EffectOutcome {
    /// The device applied the effect; the value is its receipt.
    Applied(Value),
    /// The effect was refused; nothing reached the device.
    Rejected(String),
    /// The effect may or may not have reached the device. The executor reports
    /// it once and never submits it again.
    Uncertain,
    /// No answer yet.
    Pending,
}

/// Where device effects go. The implementer owns safety adjudication,
/// freshness, final validation and the device receipt; the executor only
/// commits under the caller's rights and reports what `poll` says.
///
/// `cancel` is the invocation's cancellation token. It is cancelled when the
/// calling round is cancelled, when the macro grant is revoked and when the
/// version is retired; an effect already handed over is the implementer's to
/// wind down under that token, and the executor never submits it again.
pub trait EffectSink {
    /// Identity of one accepted effect.
    type Ticket: Clone + Debug;

    /// Take one effect for the caller round.
    ///
    /// `scope` is what the step may act under: the macro's data scope,
    /// intersected with the calling round's own scope when the host declared
    /// one. The implementer decides first and acts second: it answers with the
    /// scope it will really act under, and an answer that is wider than
    /// `scope` fails the step. The executor checks the answer.
    fn submit(
        &mut self,
        caller: &Turn,
        op: &str,
        target: Option<&ResolvedTarget>,
        args: &Value,
        scope: &DataScope,
        cancel: &Token,
    ) -> Result<(Self::Ticket, DataScope), StepError>;

    /// The state of one accepted effect. The same ticket may be polled any
    /// number of times until it leaves `Pending`.
    fn poll(&mut self, ticket: &Self::Ticket) -> EffectOutcome;
}

impl<S: EffectSink + ?Sized> EffectSink for &mut S {
    type Ticket = S::Ticket;

    fn submit(
        &mut self,
        caller: &Turn,
        op: &str,
        target: Option<&ResolvedTarget>,
        args: &Value,
        scope: &DataScope,
        cancel: &Token,
    ) -> Result<(Self::Ticket, DataScope), StepError> {
        (**self).submit(caller, op, target, args, scope, cancel)
    }

    fn poll(&mut self, ticket: &Self::Ticket) -> EffectOutcome {
        (**self).poll(ticket)
    }
}

/// What one model round may spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelBudget {
    /// Model rounds the step may still start, this one included.
    pub rounds: u32,
    /// Wall-clock microseconds left before the invocation's deadline.
    pub wall_us: u64,
}

impl ModelBudget {
    /// A budget that limits nothing.
    pub const UNLIMITED: Self = Self {
        rounds: u32::MAX,
        wall_us: u64::MAX,
    };

    /// Whether nothing may be spent at all.
    pub fn is_empty(self) -> bool {
        self.rounds == 0 || self.wall_us == 0
    }

    /// The tighter of two budgets, field by field.
    fn tighter(self, other: Self) -> Self {
        Self {
            rounds: self.rounds.min(other.rounds),
            wall_us: self.wall_us.min(other.wall_us),
        }
    }
}

/// What a model round produced for one model step.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelOutcome {
    /// The value of the step, checked against the output type the macro
    /// declared for it.
    pub value: Value,
}

/// Where model steps go. `tools` is the subset the macro declared for the
/// step, never the management tool `tg`; `budget` is what the invocation has
/// left, capped by what the calling round has left. `scope` is what the step
/// may act under, and the round has to stay inside it.
pub trait ModelStep {
    #[expect(
        clippy::too_many_arguments,
        reason = "A model step is one round: the caller, what it is asked, what it may use and what it may spend all belong to the call"
    )]
    fn run(
        &mut self,
        caller: &Turn,
        prompt: &Value,
        effort: Effort,
        tools: &[String],
        inputs: &[Value],
        scope: &DataScope,
        budget: ModelBudget,
    ) -> Result<ModelOutcome, StepError>;
}

impl<M: ModelStep + ?Sized> ModelStep for &mut M {
    fn run(
        &mut self,
        caller: &Turn,
        prompt: &Value,
        effort: Effort,
        tools: &[String],
        inputs: &[Value],
        scope: &DataScope,
        budget: ModelBudget,
    ) -> Result<ModelOutcome, StepError> {
        (**self).run(caller, prompt, effort, tools, inputs, scope, budget)
    }
}

/// Where effect targets are resolved. A query is the target template with
/// `$param` and `$step` substituted; a `{"$set": ...}` node is still a query
/// and names a dynamic collection.
///
/// The implementer resolves against the candidates of this round only, inside
/// `scope`: an object number against the current candidates, a tracking
/// reference against its own validity, a collection against its task key and
/// lease. It never answers with a position it resolved earlier. `Ok(None)` is
/// not a way to skip the step: the executor turns it into a failed step, so an
/// empty collection, a vanished object and an expired reference all fail alike.
pub trait TargetResolver {
    fn resolve(
        &mut self,
        caller: &Turn,
        op: &str,
        query: &Value,
        scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError>;
}

impl<R: TargetResolver + ?Sized> TargetResolver for &mut R {
    fn resolve(
        &mut self,
        caller: &Turn,
        op: &str,
        query: &Value,
        scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        (**self).resolve(caller, op, query, scope)
    }
}

/// The names a macro may use, bound to the instances that answer them.
///
/// A macro names a program function and a signal route by name; the kernel
/// addresses instances by handle. The host fills this directory when it
/// assembles an executor. A name that is not bound fails its step, and a
/// handle whose generation is gone is refused by the kernel.
#[derive(Clone, Debug, Default)]
pub struct Directory {
    functions: HashMap<String, HashMap<String, Handle>>,
    routes: HashMap<String, Handle>,
}

impl Directory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind a named function of a named program to the instance that runs it.
    pub fn bind_function(&mut self, program: &str, function: &str, handle: Handle) -> &mut Self {
        self.functions
            .entry(program.to_string())
            .or_default()
            .insert(function.to_string(), handle);
        self
    }

    /// Bind a signal route name to the instance that receives it.
    pub fn bind_route(&mut self, route: &str, handle: Handle) -> &mut Self {
        self.routes.insert(route.to_string(), handle);
        self
    }

    /// The instance bound to a named function.
    pub fn find_function(&self, program: &str, function: &str) -> Option<Handle> {
        self.functions
            .get(program)
            .and_then(|functions| functions.get(function))
            .copied()
    }

    /// The instance bound to a route. A route is a JSON string.
    pub fn find_route(&self, route: &Value) -> Option<Handle> {
        self.routes.get(route.as_str()?).copied()
    }
}

/// Why the host has a round to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutboundKind {
    /// A function call: the round carries arguments and a reply channel.
    Call,
    /// A signal: the round carries a payload and the kernel's sender.
    Signal,
}

/// A round the kernel started for a macro step and the host has to run.
///
/// The executor never runs a round itself. Every round it hands out must be
/// dispatched, finished or failed by the host. A round nobody takes waits in
/// the executor until it is taken or until [`StepExecutor::into_outbound`]
/// hands it back as an error; the executor never fails it behind the host's
/// back.
#[derive(Debug)]
pub struct Outbound {
    pub invocation: InvocationId,
    pub ticket: StepTicket,
    pub step: String,
    pub kind: OutboundKind,
    /// The invocation's cancellation token. It is cancelled when the calling
    /// round is cancelled, when the macro grant is revoked, when the version
    /// is retired and when the invocation ended with this step still held.
    pub cancellation: Token,
    pub turn: Turn,
}

impl Outbound {
    /// Cancel the round itself: a round the host has not dispatched yet is
    /// dropped by the kernel. Returns whether the round had a token.
    pub fn cancel_round(&self) -> bool {
        match self.turn.cancellation() {
            Some(token) => {
                Cancel::cancel(&token);
                true
            }
            None => false,
        }
    }
}

/// Rounds the kernel started for macro steps that the host never took.
#[derive(Debug)]
pub struct Undispatched(pub Vec<Outbound>);

impl std::fmt::Display for Undispatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} round(s) the kernel started for macro steps were never taken",
            self.0.len()
        )
    }
}

impl std::error::Error for Undispatched {}

/// A step the executor committed and still waits for.
#[derive(Debug)]
struct InFlight<T> {
    invocation: InvocationId,
    ticket: StepTicket,
    inner: T,
    /// The invocation's cancellation token.
    cancel: Token,
    /// The token of the round a call started, when the step placed one.
    round: Option<Token>,
}

/// Everything one macro invocation needs between two kernel borrows.
///
/// It holds a twin of the calling round, the definition of the version that
/// was invoked, the three host interfaces and what is still in flight. Bind it
/// to a kernel to get the [`KernelStepHost`] the scheduler drives.
pub struct StepExecutor<E: EffectSink, M: ModelStep, R: TargetResolver> {
    caller: Turn,
    def: Arc<MacroDef>,
    directory: Directory,
    effects: E,
    model: M,
    targets: R,
    caller_budget: ModelBudget,
    caller_scope: Option<DataScope>,
    allow_routes: Box<dyn Fn(Handle, Handle) -> bool>,
    admit_rounds: Box<dyn Fn() -> bool>,
    now: u64,
    submitted: HashSet<(InvocationId, StepTicket)>,
    /// When each invocation started, as the scheduler recorded it.
    started: HashMap<InvocationId, u64>,
    /// Model rounds this executor started, per invocation.
    model_rounds: HashMap<InvocationId, u32>,
    effects_in_flight: Vec<InFlight<E::Ticket>>,
    calls_in_flight: Vec<InFlight<Reply>>,
    outbound: Vec<Outbound>,
}

impl<E: EffectSink, M: ModelStep, R: TargetResolver> StepExecutor<E, M, R> {
    /// An executor for invocations of `def` made by `caller`'s round.
    ///
    /// The round is kept as a twin: the same round, never finished by the
    /// executor. The clock starts at the round's emission time.
    pub fn new(caller: &Turn, def: Arc<MacroDef>, effects: E, model: M, targets: R) -> Self {
        Self {
            caller: caller.twin(),
            def,
            directory: Directory::new(),
            effects,
            model,
            targets,
            caller_budget: ModelBudget::UNLIMITED,
            caller_scope: None,
            allow_routes: Box::new(|_, _| true),
            admit_rounds: Box::new(|| true),
            now: caller.fired_us(),
            submitted: HashSet::new(),
            started: HashMap::new(),
            model_rounds: HashMap::new(),
            effects_in_flight: Vec::new(),
            calls_in_flight: Vec::new(),
            outbound: Vec::new(),
        }
    }

    /// The names the macro's program and signal steps may use.
    pub fn with_directory(mut self, directory: Directory) -> Self {
        self.directory = directory;
        self
    }

    /// What the calling round has left for model steps. The default limits
    /// nothing.
    pub fn caller_budget(mut self, budget: ModelBudget) -> Self {
        self.caller_budget = budget;
        self
    }

    /// What the calling round has left for model steps, as it changes.
    pub fn set_caller_budget(&mut self, budget: ModelBudget) {
        self.caller_budget = budget;
    }

    /// The data the calling round may touch. With one, every step acts under
    /// the macro's data scope intersected with it. Without one the executor
    /// cannot narrow the macro's scope, and the three interfaces have to
    /// intersect it with the caller's own scope themselves.
    pub fn caller_scope(mut self, scope: DataScope) -> Self {
        self.caller_scope = Some(scope);
        self
    }

    /// The data scope declared for the calling round, if any.
    pub fn declared_caller_scope(&self) -> Option<&DataScope> {
        self.caller_scope.as_ref()
    }

    /// The host's route check, on top of the kernel's own: it decides whether
    /// `from` may reach `to` through a call or a signal step. The default
    /// allows every route the directory binds. The kernel calls it with the
    /// kernel lent out: it must not borrow a [`KernelCell`].
    pub fn allow_routes(mut self, allow: impl Fn(Handle, Handle) -> bool + 'static) -> Self {
        self.allow_routes = Box::new(allow);
        self
    }

    /// The host's admission check for a round a signal starts. The default
    /// admits every round. The kernel calls it with the kernel lent out: it
    /// must not borrow a [`KernelCell`].
    pub fn admit_rounds(mut self, admit: impl Fn() -> bool + 'static) -> Self {
        self.admit_rounds = Box::new(admit);
        self
    }

    /// Bind the executor to a kernel until the returned host is dropped.
    pub fn bind<'k>(&mut self, cell: KernelCell<'k>) -> KernelStepHost<'k, '_, E, M, R> {
        KernelStepHost { cell, parts: self }
    }

    /// Finish with this executor.
    ///
    /// Every round the kernel started for a macro step has to have been taken
    /// with [`KernelStepHost::take_outbound`]. What is left is handed back as
    /// an error for the host to dispatch or to fail: the executor never fails
    /// a round itself, and a forgotten one is never reported as an uncertain
    /// step.
    pub fn into_outbound(self) -> Result<(), Undispatched> {
        if self.outbound.is_empty() {
            Ok(())
        } else {
            Err(Undispatched(self.outbound))
        }
    }

    /// Forget what is remembered about one finished invocation. A step that is
    /// still in flight may still be polled; its answer is then dropped.
    pub fn forget(&mut self, invocation: InvocationId) {
        self.submitted.retain(|(id, _)| *id != invocation);
        self.started.remove(&invocation);
        self.model_rounds.remove(&invocation);
    }

    pub fn caller(&self) -> &Turn {
        &self.caller
    }

    /// The definition of the version this executor serves.
    pub fn definition(&self) -> &MacroDef {
        &self.def
    }

    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    pub fn directory_mut(&mut self) -> &mut Directory {
        &mut self.directory
    }

    pub fn effects(&self) -> &E {
        &self.effects
    }

    pub fn effects_mut(&mut self) -> &mut E {
        &mut self.effects
    }

    pub fn model(&self) -> &M {
        &self.model
    }

    pub fn model_mut(&mut self) -> &mut M {
        &mut self.model
    }

    pub fn targets(&self) -> &R {
        &self.targets
    }

    pub fn targets_mut(&mut self) -> &mut R {
        &mut self.targets
    }

    /// The latest time the host injected.
    pub fn now(&self) -> u64 {
        self.now
    }

    /// Effects handed to the sink and not answered yet.
    pub fn effects_in_flight(&self) -> usize {
        self.effects_in_flight.len()
    }

    /// Calls placed on the kernel and not answered yet.
    pub fn calls_in_flight(&self) -> usize {
        self.calls_in_flight.len()
    }

    /// Rounds the host has not taken yet.
    pub fn outbound(&self) -> usize {
        self.outbound.len()
    }

    /// Note when the scheduler started an invocation.
    fn observe(&mut self, runner: &MacroRunner, id: InvocationId) {
        // The start time never changes once recorded, and every poll of an
        // invocation with steps still in flight would otherwise clone its
        // whole report again just to read the same field.
        if self.started.contains_key(&id) {
            return;
        }
        if let Some(report) = runner.report(id) {
            self.started.insert(id, report.started_us);
        }
    }

    /// What a step may act under: the macro's scope, intersected with the
    /// calling round's own scope when the host declared one.
    fn effective_scope<'a>(&self, declared: &'a DataScope) -> Cow<'a, DataScope> {
        match &self.caller_scope {
            Some(caller) => Cow::Owned(intersect_scope(declared, caller)),
            None => Cow::Borrowed(declared),
        }
    }
}

/// A [`StepExecutor`] bound to a kernel: the `StepHost` the scheduler drives.
///
/// Every step is committed inside the scheduler's call, under the caller's
/// live rights, so nothing is left to a later pass.
pub struct KernelStepHost<'k, 's, E: EffectSink, M: ModelStep, R: TargetResolver> {
    cell: KernelCell<'k>,
    parts: &'s mut StepExecutor<E, M, R>,
}

impl<'k, E: EffectSink, M: ModelStep, R: TargetResolver> KernelStepHost<'k, '_, E, M, R> {
    /// The kernel's live authority view, for a direct `MacroRunner` call.
    pub fn authority(&self) -> KernelCell<'k> {
        self.cell.clone()
    }

    /// Inject the host's time. It never moves backwards.
    pub fn at(&mut self, now: u64) -> &mut Self {
        self.parts.now = self.parts.now.max(now);
        self
    }

    /// Start every step that is ready. The host's time is `now`.
    pub fn advance(
        &mut self,
        runner: &mut MacroRunner,
        id: InvocationId,
        now: u64,
    ) -> Result<Progress, Reject> {
        self.at(now);
        self.parts.observe(runner, id);
        self.cancel_rounds();
        let authority = self.cell.clone();
        runner.advance(&authority, self, id, now)
    }

    /// Report what the sink and the kernel answered since the last call.
    ///
    /// Settling a step starts its successors, so this call may leave rounds
    /// behind as well: take them with [`Self::take_outbound`] before the tick
    /// ends. A step whose invocation is gone or already settled is dropped: an
    /// answer is recorded when it can be, and never changes a delivered
    /// result.
    pub fn poll(&mut self, runner: &mut MacroRunner, now: u64) -> Progress {
        self.at(now);
        let mut total = Progress::default();

        // A cancelled invocation takes the rounds it started with it.
        if !self.parts.calls_in_flight.is_empty() || !self.parts.outbound.is_empty() {
            self.cancel_rounds();
        }
        if self.parts.effects_in_flight.is_empty() && self.parts.calls_in_flight.is_empty() {
            return total;
        }

        let mut results: Vec<(InvocationId, StepTicket, Result<Value, StepError>)> = Vec::new();

        let mut idx = 0;
        while idx < self.parts.effects_in_flight.len() {
            let invocation = self.parts.effects_in_flight[idx].invocation;
            self.parts.observe(runner, invocation);
            let outcome = self
                .parts
                .effects
                .poll(&self.parts.effects_in_flight[idx].inner);
            match outcome {
                EffectOutcome::Pending => {
                    idx += 1;
                }
                EffectOutcome::Applied(receipt) => {
                    let in_flight = self.parts.effects_in_flight.remove(idx);
                    results.push((in_flight.invocation, in_flight.ticket, Ok(receipt)));
                }
                EffectOutcome::Rejected(reason) => {
                    let in_flight = self.parts.effects_in_flight.remove(idx);
                    results.push((
                        in_flight.invocation,
                        in_flight.ticket,
                        Err(StepError::Rejected { detail: reason }),
                    ));
                }
                EffectOutcome::Uncertain => {
                    let in_flight = self.parts.effects_in_flight.remove(idx);
                    results.push((
                        in_flight.invocation,
                        in_flight.ticket,
                        Err(StepError::Uncertain {
                            detail: "the device may or may not have applied the effect".to_string(),
                        }),
                    ));
                }
            }
        }

        if !self.parts.calls_in_flight.is_empty() {
            for idx in 0..self.parts.calls_in_flight.len() {
                let invocation = self.parts.calls_in_flight[idx].invocation;
                self.parts.observe(runner, invocation);
            }
            let StepExecutor {
                caller,
                calls_in_flight,
                ..
            } = &mut *self.parts;
            // Acquire the kernel cell once across every in-flight call instead
            // of locking per call; `Err(Lent)` leaves them pending for the next poll.
            let _ = self.cell.read(|kernel| {
                let mut idx = 0;
                while idx < calls_in_flight.len() {
                    match calls_in_flight[idx].inner.poll(kernel, caller) {
                        Poll::Pending => {
                            idx += 1;
                        }
                        Poll::Returned(value) => {
                            let in_flight = calls_in_flight.remove(idx);
                            results.push((in_flight.invocation, in_flight.ticket, Ok(value)));
                        }
                        Poll::Cancelled => {
                            let in_flight = calls_in_flight.remove(idx);
                            results.push((
                                in_flight.invocation,
                                in_flight.ticket,
                                Err(StepError::Uncertain {
                                    detail: "the call was cancelled before it answered".to_string(),
                                }),
                            ));
                        }
                    }
                }
            });
        }

        for (invocation, ticket, result) in results {
            let authority = self.cell.clone();
            if let Ok(progress) = runner.settle(&authority, self, invocation, ticket, result, now) {
                total.started.extend(progress.started);
                total.finished.extend(progress.finished);
                if progress.outcome.is_some() {
                    total.outcome = progress.outcome;
                }
            }
        }
        total
    }

    /// The rounds the kernel started for macro steps and the host has to run.
    /// They wait in the executor until they are taken.
    pub fn take_outbound(&mut self) -> Vec<Outbound> {
        std::mem::take(&mut self.parts.outbound)
    }

    pub fn executor(&self) -> &StepExecutor<E, M, R> {
        self.parts
    }

    pub fn executor_mut(&mut self) -> &mut StepExecutor<E, M, R> {
        self.parts
    }

    /// A cancelled invocation takes the rounds it started with it: the round
    /// of a call the executor placed, and every round nobody took yet.
    fn cancel_rounds(&self) {
        for in_flight in &self.parts.calls_in_flight {
            if Cancel::cancelled(&in_flight.cancel)
                && let Some(round) = &in_flight.round
            {
                Cancel::cancel(round);
            }
        }
        for round in &self.parts.outbound {
            if Cancel::cancelled(&round.cancellation) {
                round.cancel_round();
            }
        }
    }

    /// The commit check every step passes before it leaves the executor: the
    /// invocation is not cancelled, the step is inside what the macro
    /// declared, and the caller still exists and still holds the bits.
    fn commit(&self, rights: Rights, cancel: &Token, what: &str) -> Result<(), StepError> {
        if Cancel::cancelled(cancel) {
            return Err(StepError::Rejected {
                detail: format!("{what} was cancelled before it was committed"),
            });
        }
        if !self.parts.def.required_rights.rights().contains(rights) {
            return Err(StepError::Rejected {
                detail: format!("{what} needs rights the macro does not declare"),
            });
        }
        let caller = self.parts.caller.source();
        let live = self.cell.read(|kernel| {
            let alive = kernel.permits(caller, Rights::default());
            let allowed = if !alive {
                false
            } else if rights == Rights::default() {
                true
            } else {
                kernel.permits(caller, rights)
            };
            (alive, allowed)
        });
        let (alive, allowed) = live.map_err(|_| StepError::Rejected {
            detail: Lent.to_string(),
        })?;
        if !alive {
            return Err(StepError::Rejected {
                detail: "the calling instance is gone".to_string(),
            });
        }
        if !allowed {
            return Err(StepError::Rejected {
                detail: format!("the caller no longer holds what {what} needs"),
            });
        }
        Ok(())
    }

    /// What a model step may spend: what the invocation has left of its model
    /// rounds and of its wall clock, capped by what the calling round has
    /// left.
    fn model_budget(&self, invocation: InvocationId) -> ModelBudget {
        let budget = &self.parts.def.budget;
        let rounds = budget.max_model_rounds.saturating_sub(
            self.parts
                .model_rounds
                .get(&invocation)
                .copied()
                .unwrap_or(0),
        );
        let wall_us = match self.parts.started.get(&invocation) {
            Some(started) => started
                .saturating_add(budget.max_wall_ms.saturating_mul(1_000))
                .saturating_sub(self.parts.now),
            // Without the scheduler's record only the declared total is known.
            None => budget.max_wall_ms.saturating_mul(1_000),
        };
        ModelBudget { rounds, wall_us }.tighter(self.parts.caller_budget)
    }
}

impl<E: EffectSink, M: ModelStep, R: TargetResolver> StepHost for KernelStepHost<'_, '_, E, M, R> {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError> {
        // Marked before anything else: a step is submitted at most once,
        // whatever the answer of this attempt is.
        if !self
            .parts
            .submitted
            .insert((request.invocation, request.ticket))
        {
            return Err(StepError::Rejected {
                detail: "this effect was already submitted".to_string(),
            });
        }
        self.commit(request.rights, &request.cancellation, "the effect")?;
        let scope = &self.parts.def.effects;
        if !scope.actions.contains(&request.op) {
            return Err(StepError::Rejected {
                detail: format!("action `{}` is outside the effect scope", request.op),
            });
        }
        if let Some(resource) = request
            .resources
            .iter()
            .find(|resource| !scope.resources.contains(resource))
        {
            return Err(StepError::Rejected {
                detail: format!("resource `{resource}` is outside the effect scope"),
            });
        }
        if request.high_risk && !scope.allow_high_risk {
            return Err(StepError::Rejected {
                detail: "the effect scope does not allow a high-risk effect".to_string(),
            });
        }
        let allowed = self.parts.effective_scope(&request.data_scope);
        let (ticket, used) = self.parts.effects.submit(
            &self.parts.caller,
            &request.op,
            request.target.as_ref(),
            &request.args,
            &allowed,
            &request.cancellation,
        )?;
        if !scope_within(&used, &allowed) {
            return Err(StepError::Rejected {
                detail: "the sink answered with a data scope wider than the step may use"
                    .to_string(),
            });
        }
        self.parts.effects_in_flight.push(InFlight {
            invocation: request.invocation,
            ticket: request.ticket,
            inner: ticket,
            cancel: request.cancellation,
            round: None,
        });
        Ok(Submission::Accepted)
    }

    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError> {
        self.commit(request.rights, &request.cancellation, "the program call")?;
        let to = self
            .parts
            .directory
            .find_function(&request.program, &request.function)
            .ok_or_else(|| StepError::Rejected {
                detail: format!(
                    "no function `{}` of program `{}` is bound",
                    request.function, request.program
                ),
            })?;
        let parts = &*self.parts;
        let call = self.cell.with(|kernel| {
            kernel.call(
                &parts.caller,
                to,
                CallArgs::from(request.args),
                parts.now,
                |from, to| (parts.allow_routes)(from, to),
                || (parts.admit_rounds)(),
            )
        });
        let (turn, reply) = call
            .map_err(|_| StepError::Rejected {
                detail: Lent.to_string(),
            })?
            .ok_or_else(|| StepError::Rejected {
                detail: "the kernel refused the call".to_string(),
            })?;
        let round = turn.cancellation();
        self.parts.outbound.push(Outbound {
            invocation: request.invocation,
            ticket: request.ticket,
            step: request.step,
            kind: OutboundKind::Call,
            cancellation: request.cancellation.clone(),
            turn,
        });
        self.parts.calls_in_flight.push(InFlight {
            invocation: request.invocation,
            ticket: request.ticket,
            inner: reply,
            cancel: request.cancellation,
            round,
        });
        Ok(Submission::Accepted)
    }

    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError> {
        self.commit(request.rights, &request.cancellation, "the signal")?;
        // A signal answers whether it was delivered. Any other declared output
        // could only be answered after the fact, as a type error, with the
        // signal already sent: refuse it before anything leaves.
        if let Some(declared) = self
            .parts
            .def
            .steps
            .iter()
            .find(|step| step.id == request.step)
            .and_then(|step| step.output.as_ref())
            .filter(|output| output.ty != ValueType::Bool)
        {
            return Err(StepError::Rejected {
                detail: format!(
                    "a signal step may only declare a bool output, not {:?}",
                    declared.ty
                ),
            });
        }
        let to = self
            .parts
            .directory
            .find_route(&request.route)
            .ok_or_else(|| StepError::Rejected {
                detail: format!("no route `{}` is bound", request.route),
            })?;
        let parts = &*self.parts;
        let sent = self.cell.with(|kernel| {
            kernel.signal_with(
                &parts.caller,
                to,
                Some(request.payload),
                parts.now,
                |from, to| (parts.allow_routes)(from, to),
                || (parts.admit_rounds)(),
            )
        });
        match sent {
            Err(Lent) => Err(StepError::Rejected {
                detail: Lent.to_string(),
            }),
            Ok(Err(error)) => Err(StepError::Rejected {
                detail: format!("the kernel refused the payload: {error:?}"),
            }),
            Ok(Ok(None)) => Err(StepError::Rejected {
                detail: "the kernel refused the signal".to_string(),
            }),
            Ok(Ok(Some(turn))) => {
                self.parts.outbound.push(Outbound {
                    invocation: request.invocation,
                    ticket: request.ticket,
                    step: request.step,
                    kind: OutboundKind::Signal,
                    cancellation: request.cancellation.clone(),
                    turn,
                });
                Ok(Submission::Done(json!(true)))
            }
        }
    }

    fn model(&mut self, mut request: ModelRequest) -> Result<Submission, StepError> {
        self.commit(request.rights, &request.cancellation, "the model round")?;
        let declared = self
            .parts
            .def
            .steps
            .iter()
            .find(|step| step.id == request.step)
            .and_then(|step| match &step.body {
                StepBody::Model(model) => Some(&model.tools),
                _ => None,
            })
            .ok_or_else(|| StepError::Rejected {
                detail: format!("step `{}` is no model step of this version", request.step),
            })?;
        if let Some(tool) = request.tools.iter().find(|tool| !declared.contains(tool)) {
            return Err(StepError::Rejected {
                detail: format!("tool `{tool}` is not declared for this step"),
            });
        }
        // The management tool is never part of a macro step's tool set.
        request.tools.retain(|tool| tool.as_str() != "tg");
        let budget = self.model_budget(request.invocation);
        if budget.is_empty() {
            return Err(StepError::Rejected {
                detail: "no model budget is left for this step".to_string(),
            });
        }
        *self
            .parts
            .model_rounds
            .entry(request.invocation)
            .or_insert(0) += 1;
        let allowed = self.parts.effective_scope(&request.data_scope);
        let parts = &mut *self.parts;
        let outcome = parts.model.run(
            &parts.caller,
            &request.prompt,
            request.effort,
            &request.tools,
            &request.inputs,
            &allowed,
            budget,
        )?;
        Ok(Submission::Done(outcome.value))
    }

    fn resolve_target(
        &mut self,
        request: TargetRequest,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        self.commit(request.rights, &request.cancellation, "the target query")?;
        let allowed = self.parts.effective_scope(&request.data_scope);
        let parts = &mut *self.parts;
        match parts
            .targets
            .resolve(&parts.caller, &request.op, &request.query, &allowed)?
        {
            Some(target) => Ok(Some(target)),
            // Nothing to act on is a failed resolution, not a quiet skip: the
            // step would otherwise let the macro go on as if it had acted.
            None => Err(StepError::Failed {
                detail: "the target query matched nothing in this round".to_string(),
            }),
        }
    }
}
