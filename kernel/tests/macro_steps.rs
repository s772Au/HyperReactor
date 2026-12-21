//! Macro step executor (T-RESTORE-A): `KernelStepHost` with a fake device, a
//! fake model and a fake scene. Nothing here touches a real device, a real
//! model or a clock of its own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::Rc;

use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::contract::perm::Level;
use hyperreactor_kernel::entries::{Access, Entry};
use hyperreactor_kernel::harness::Harness;
use hyperreactor_kernel::inference::Effort;
use hyperreactor_kernel::macros::step_host::{
    Directory, EffectOutcome, EffectSink, KernelCell, ModelBudget, ModelOutcome, ModelStep,
    Outbound, OutboundKind, StepExecutor, TargetResolver, intersect_scope, scope_within,
};
use hyperreactor_kernel::macros::{
    Authority, BudgetKind, CancelReason, Capability, DataScope, EffectScope, EffectStep, Failure,
    GrantId, Invalid, MacroBudget, MacroDef, MacroLifetime, MacroRunner, ModelStep as ModelStepDef,
    Outcome, OutputSpec, ParamSpec, Principal, ProgramStep, Reject, ResolvedTarget, ReturnStep,
    RightsSpec, SignalStep, SkipReason, Step, StepBody, StepError, StepFailure, StepStatus, Token,
    ValueTemplate, ValueType,
};
use hyperreactor_kernel::programs::{Invocation, Limits, Policy};
use hyperreactor_kernel::triggers::{Event, Source, Target, Trigger};
use hyperreactor_kernel::{Decision, Handle, Kernel, Rights, Ring as KernelRing, Turn};
use serde_json::{Value, json};

const NOW: u64 = 1_000;

fn rights() -> Rights {
    Rights::HID | Rights::TTS | Rights::SIGNAL | Rights::RUN | Rights::INFERENCE
}

// ------------------------------------------------------------- fakes ----

/// One effect a fake device accepted.
#[derive(Clone)]
struct Submitted {
    op: String,
    target: Option<Value>,
    args: Value,
    /// The scope the executor allowed.
    scope: DataScope,
    /// The scope the device answered with.
    used: DataScope,
    caller: Handle,
    cancel: Token,
}

/// A fake device. It records what it accepted and answers each ticket from
/// what the test settles; nothing is applied on its own.
#[derive(Default)]
struct Device {
    submitted: Vec<Submitted>,
    outcomes: HashMap<u64, EffectOutcome>,
    refused: HashMap<usize, StepError>,
    /// What each calling round may touch, when the device is told.
    caller_scopes: HashMap<Handle, DataScope>,
    /// Answer with a scope wider than the one allowed, and act on nothing.
    widen: bool,
}

impl Device {
    /// Refuse the n-th submission, counting from zero, before anything
    /// reaches the device.
    fn refuse(&mut self, index: usize, error: StepError) {
        self.refused.insert(index, error);
    }

    /// Answer the n-th submission, counting from zero.
    fn settle(&mut self, index: usize, outcome: EffectOutcome) {
        self.outcomes.insert(index as u64 + 1, outcome);
    }

    fn accept(
        &mut self,
        caller: &Turn,
        op: &str,
        target: Option<&ResolvedTarget>,
        args: &Value,
        scope: &DataScope,
        cancel: &Token,
    ) -> Result<(u64, DataScope), StepError> {
        let index = self.submitted.len();
        if let Some(error) = self.refused.get(&index) {
            return Err(error.clone());
        }
        // Decide first, act second: the scope the device will act under is
        // the allowed one intersected with what the caller may touch.
        let used = match self.caller_scopes.get(&caller.source()) {
            Some(caller) => intersect_scope(scope, caller),
            None => scope.clone(),
        };
        if self.widen {
            let wider = DataScope {
                services: used.services.clone(),
                origins: used
                    .origins
                    .iter()
                    .cloned()
                    .chain(["https://elsewhere.test".to_string()])
                    .collect(),
                denied_origins: Vec::new(),
                read_only: false,
                max_bytes: None,
            };
            return Ok((index as u64 + 1, wider));
        }
        self.submitted.push(Submitted {
            op: op.to_string(),
            target: target.map(|target| target.value.clone()),
            args: args.clone(),
            scope: scope.clone(),
            used: used.clone(),
            caller: caller.source(),
            cancel: cancel.clone(),
        });
        Ok((index as u64 + 1, used))
    }

    fn answer(&mut self, ticket: &u64) -> EffectOutcome {
        self.outcomes
            .remove(ticket)
            .unwrap_or(EffectOutcome::Pending)
    }
}

/// One model round a fake model was asked for.
#[derive(Clone)]
struct ModelCall {
    prompt: Value,
    effort: Effort,
    tools: Vec<String>,
    inputs: Vec<Value>,
    scope: DataScope,
    budget: ModelBudget,
    caller: Handle,
}

#[derive(Default)]
struct Model {
    calls: Vec<ModelCall>,
    answer: Option<Result<ModelOutcome, StepError>>,
}

impl Model {
    #[expect(clippy::too_many_arguments, reason = "mirrors the ModelStep interface")]
    fn ask(
        &mut self,
        caller: &Turn,
        prompt: &Value,
        effort: Effort,
        tools: &[String],
        inputs: &[Value],
        scope: &DataScope,
        budget: ModelBudget,
    ) -> Result<ModelOutcome, StepError> {
        self.calls.push(ModelCall {
            prompt: prompt.clone(),
            effort,
            tools: tools.to_vec(),
            inputs: inputs.to_vec(),
            scope: scope.clone(),
            budget,
            caller: caller.source(),
        });
        self.answer.clone().unwrap_or_else(|| {
            Ok(ModelOutcome {
                value: json!("answer"),
            })
        })
    }
}

/// A fake scene. It only ever answers from the candidates it holds right now.
#[derive(Default)]
struct Scene {
    /// Current candidates, by tracking reference.
    objects: HashMap<String, Value>,
    /// Current members of each dynamic set, by its `kind`.
    sets: HashMap<String, Vec<Value>>,
    /// References that are no longer valid.
    stale: Vec<String>,
    queries: Vec<Value>,
}

impl Scene {
    fn resolve(
        &mut self,
        op: &str,
        query: &Value,
        _scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        self.queries.push(query.clone());
        match query {
            Value::String(reference) if self.stale.contains(reference) => {
                Err(StepError::Rejected {
                    detail: format!("tracking reference `{reference}` is no longer valid"),
                })
            }
            Value::String(reference) => self
                .objects
                .get(reference)
                .map(|value| {
                    Some(ResolvedTarget {
                        value: value.clone(),
                    })
                })
                .ok_or_else(|| StepError::Failed {
                    detail: format!("object `{reference}` is gone from the {op} candidates"),
                }),
            Value::Object(map) if map.len() == 1 && map.contains_key("$set") => {
                let kind = map["$set"]
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(self
                    .sets
                    .get(kind)
                    .and_then(|members| members.first())
                    .map(|value| ResolvedTarget {
                        value: value.clone(),
                    }))
            }
            other => Err(StepError::Failed {
                detail: format!("cannot resolve {other}"),
            }),
        }
    }
}

impl EffectSink for Device {
    type Ticket = u64;

    fn submit(
        &mut self,
        caller: &Turn,
        op: &str,
        target: Option<&ResolvedTarget>,
        args: &Value,
        scope: &DataScope,
        cancel: &Token,
    ) -> Result<(u64, DataScope), StepError> {
        self.accept(caller, op, target, args, scope, cancel)
    }

    fn poll(&mut self, ticket: &u64) -> EffectOutcome {
        self.answer(ticket)
    }
}

impl ModelStep for Model {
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
        self.ask(caller, prompt, effort, tools, inputs, scope, budget)
    }
}

impl TargetResolver for Scene {
    fn resolve(
        &mut self,
        _caller: &Turn,
        op: &str,
        query: &Value,
        scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        Scene::resolve(self, op, query, scope)
    }
}

/// A shared handle on the fake device, so a test can look at it and settle
/// tickets while an executor holds it.
#[derive(Clone, Default)]
struct DeviceSink(Rc<RefCell<Device>>);

impl Deref for DeviceSink {
    type Target = Rc<RefCell<Device>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl EffectSink for DeviceSink {
    type Ticket = u64;

    fn submit(
        &mut self,
        caller: &Turn,
        op: &str,
        target: Option<&ResolvedTarget>,
        args: &Value,
        scope: &DataScope,
        cancel: &Token,
    ) -> Result<(u64, DataScope), StepError> {
        self.0
            .borrow_mut()
            .submit(caller, op, target, args, scope, cancel)
    }

    fn poll(&mut self, ticket: &u64) -> EffectOutcome {
        self.0.borrow_mut().poll(ticket)
    }
}

#[derive(Clone, Default)]
struct ModelSink(Rc<RefCell<Model>>);

impl Deref for ModelSink {
    type Target = Rc<RefCell<Model>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ModelStep for ModelSink {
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
        self.0
            .borrow_mut()
            .run(caller, prompt, effort, tools, inputs, scope, budget)
    }
}

#[derive(Clone, Default)]
struct SceneResolver(Rc<RefCell<Scene>>);

impl Deref for SceneResolver {
    type Target = Rc<RefCell<Scene>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TargetResolver for SceneResolver {
    fn resolve(
        &mut self,
        _caller: &Turn,
        op: &str,
        query: &Value,
        scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        self.0.borrow_mut().resolve(op, query, scope)
    }
}

type Sinks = (DeviceSink, ModelSink, SceneResolver);

fn sinks() -> Sinks {
    (
        DeviceSink(Rc::new(RefCell::new(Device::default()))),
        ModelSink(Rc::new(RefCell::new(Model::default()))),
        SceneResolver(Rc::new(RefCell::new(Scene::default()))),
    )
}

// ------------------------------------------------------- definitions ----

fn budget() -> MacroBudget {
    MacroBudget {
        max_model_rounds: 0,
        max_program_calls: 4,
        max_effects: 8,
        max_wall_ms: 1_000,
        max_steps: 16,
    }
}

fn scope() -> EffectScope {
    EffectScope {
        actions: vec!["click".into(), "speak".into()],
        resources: vec!["pointer".into(), "voice".into()],
        max_effects: 8,
        allow_high_risk: false,
    }
}

/// A definition whose `required_rights` is exactly the union of its steps.
fn definition(id: &str, version: u32, steps: Vec<Step>) -> MacroDef {
    let required_rights = RightsSpec::new(
        steps
            .iter()
            .flat_map(|step| step.rights.bits().iter().copied()),
    );
    MacroDef {
        id: id.to_string(),
        version,
        name: id.to_string(),
        description: "a test macro".to_string(),
        owner: "T1".to_string(),
        ring: Ring::Supervisor,
        params: Vec::new(),
        returns: ValueType::Text,
        steps,
        effects: scope(),
        data_scope: DataScope::default(),
        budget: budget(),
        lifetime: MacroLifetime::default(),
        required_rights,
    }
}

fn param(name: &str, ty: ValueType, required: bool) -> ParamSpec {
    ParamSpec {
        name: name.to_string(),
        ty,
        required,
        default: None,
        description: String::new(),
    }
}

fn after(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

fn step(id: &str, deps: &[&str], rights: RightsSpec, body: StepBody) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights,
        body,
    }
}

fn effect(id: &str, op: &str, target: Option<Value>, args: Value, deps: &[&str]) -> Step {
    step(
        id,
        deps,
        RightsSpec::new([Capability::Hid]),
        StepBody::Effect(EffectStep {
            op: op.to_string(),
            target: target.map(ValueTemplate::new),
            args: ValueTemplate::new(args),
            resources: vec!["pointer".to_string()],
            high_risk: false,
        }),
    )
}

fn click(id: &str, target: Option<Value>, args: Value, deps: &[&str]) -> Step {
    effect(id, "click", target, args, deps)
}

fn call(id: &str, function: &str, args: Value, deps: &[&str]) -> Step {
    step(
        id,
        deps,
        RightsSpec::new([Capability::Run, Capability::Signal]),
        StepBody::Program(ProgramStep {
            program: "P17".to_string(),
            function: function.to_string(),
            args: ValueTemplate::new(args),
        }),
    )
}

fn signal(id: &str, route: &str, payload: Value, deps: &[&str]) -> Step {
    step(
        id,
        deps,
        RightsSpec::new([Capability::Signal]),
        StepBody::Signal(SignalStep {
            route: ValueTemplate::new(json!(route)),
            payload: ValueTemplate::new(payload),
        }),
    )
}

fn ask(id: &str, prompt: Value, tools: &[&str], inputs: Vec<Value>, deps: &[&str]) -> Step {
    step(
        id,
        deps,
        RightsSpec::new([Capability::Inference]),
        StepBody::Model(ModelStepDef {
            prompt: ValueTemplate::new(prompt),
            effort: Effort::Low,
            tools: tools.iter().map(|tool| tool.to_string()).collect(),
            inputs: inputs.into_iter().map(ValueTemplate::new).collect(),
        }),
    )
}

fn ret(id: &str, value: Value, deps: &[&str]) -> Step {
    step(
        id,
        deps,
        RightsSpec::default(),
        StepBody::Return(ReturnStep {
            value: ValueTemplate::new(value),
        }),
    )
}

/// Declare the typed output of a step.
fn output(mut step: Step, name: &str, ty: ValueType) -> Step {
    step.output = Some(OutputSpec {
        name: name.to_string(),
        ty,
    });
    step
}

// -------------------------------------------------------------- world ----

fn trigger(target: Target, source: Source) -> Trigger {
    Trigger {
        target,
        source,
        expires_us: 10_000_000,
        max_fires: 64.try_into().unwrap(),
        policy: None,
    }
}

fn install(kernel: &mut Kernel) {
    assert!(kernel.install_program(
        17,
        Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 4.try_into().unwrap(),
            default: Policy::Parallel,
            rights: Rights::ALL,
        }
    ));
}

fn export(kernel: &mut Kernel, name: &str) -> Target {
    kernel
        .export(
            17,
            name,
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: Policy::Parallel,
                rights: Rights::ALL,
            },
        )
        .expect("export the function")
}

struct World {
    kernel: Kernel,
    runner: MacroRunner,
    /// A Ring 1 author with every bit.
    author: Turn,
    /// A Ring 2 caller with the bits it was given.
    reactor: Turn,
    reactor_handle: Handle,
    /// The instance that runs `predict` of program 17.
    predict: Handle,
    predict_target: Target,
    /// The instance that receives the `orders` route.
    orders: Handle,
}

fn world(reactor_rights: Rights) -> World {
    let mut kernel = Kernel::new(4);
    install(&mut kernel);
    let predict_target = export(&mut kernel, "predict");
    let author_handle = kernel
        .register_in_ring(
            KernelRing::Supervisor,
            0,
            Rights::ALL,
            trigger(Target::Llm, Source::External),
        )
        .expect("register the author");
    let author = kernel
        .trigger(author_handle, Event::External, NOW, || true)
        .expect("emit the author round");
    let reactor_handle = kernel
        .register_in_ring(
            KernelRing::Reactor,
            1,
            reactor_rights | Rights::FIRE,
            trigger(Target::Llm, Source::External),
        )
        .expect("register the reactor");
    let reactor = kernel
        .trigger(reactor_handle, Event::External, NOW, || true)
        .expect("emit the reactor round");
    let predict = kernel
        .register_in_ring(
            KernelRing::Reactor,
            2,
            Rights::ALL,
            trigger(predict_target, Source::Signal),
        )
        .expect("register the function instance");
    let orders = kernel
        .register_in_ring(
            KernelRing::Reactor,
            3,
            Rights::ALL,
            trigger(Target::Llm, Source::Signal),
        )
        .expect("register the signal receiver");
    // The caller's own grant on the function it may call.
    assert!(kernel.set_call_grant(reactor_handle, predict_target, true));
    World {
        kernel,
        runner: MacroRunner::new(),
        author,
        reactor,
        reactor_handle,
        predict,
        predict_target,
        orders,
    }
}

fn directory(predict: Handle, orders: Handle) -> Directory {
    let mut directory = Directory::new();
    directory
        .bind_function("P17", "predict", predict)
        .bind_route("orders", orders);
    directory
}

fn publish(runner: &mut MacroRunner, author: &Turn, def: MacroDef) {
    runner
        .publish(Some(author), def, 0)
        .unwrap_or_else(|error| panic!("publish: {error}"));
}

fn rejected(runner: &mut MacroRunner, author: &Turn, def: MacroDef) -> Reject {
    let reject = runner
        .publish(Some(author), def, 0)
        .expect_err("the definition must be refused");
    assert!(
        runner.registry().is_empty(),
        "a refused definition must leave no record, got {reject}"
    );
    reject
}

fn grant(runner: &mut MacroRunner, holder: Handle, id: &str, version: u32) -> GrantId {
    runner
        .grant(None, Principal::Trigger(holder), id, version, Level::Use, 0)
        .expect("the host grants use")
}

fn executor(
    caller: &Turn,
    runner: &MacroRunner,
    id: &str,
    version: u32,
    sinks: &Sinks,
    directory: Directory,
) -> StepExecutor<DeviceSink, ModelSink, SceneResolver> {
    let def = runner
        .get(id, version)
        .expect("the version is published")
        .def
        .clone();
    StepExecutor::new(
        caller,
        def,
        sinks.0.clone(),
        sinks.1.clone(),
        sinks.2.clone(),
    )
    .with_directory(directory)
}

/// What the host saw when it ran one round the executor handed out.
struct Ran {
    step: String,
    kind: OutboundKind,
    args: Option<Value>,
    payload: Option<Value>,
    sender: Option<Handle>,
    caller: Option<Handle>,
}

/// The host's part: run one round. A call is queued on its program, answers
/// and finishes; a signal round is read and finished.
fn run_round(kernel: &mut Kernel, round: Outbound, reply: Option<Value>) -> Ran {
    let Outbound {
        step, kind, turn, ..
    } = round;
    let ran = Ran {
        step,
        kind,
        args: turn.arguments().cloned(),
        payload: turn.signal_payload().cloned(),
        sender: turn.sender(),
        caller: turn.caller(),
    };
    match kind {
        OutboundKind::Call => {
            kernel
                .enqueue_program(Invocation { turn, event: 1 })
                .expect("the callee is queued");
            let mut job = kernel
                .next_program(17, NOW + 10, |_| panic!("no round is cancelled"))
                .expect("the callee runs");
            assert!(kernel.reply(&mut job.turn, reply.expect("a call answers")));
            let _ = kernel.finish(job.turn, Decision::Silent);
        }
        OutboundKind::Signal => {
            let _ = kernel.finish(turn, Decision::Silent);
        }
    }
    ran
}

fn status(
    runner: &MacroRunner,
    id: hyperreactor_kernel::macros::InvocationId,
    step: usize,
) -> StepStatus {
    runner.report(id).expect("the invocation is known").steps[step]
        .status
        .clone()
}

// ------------------------------------------------------------- effects ----

#[test]
fn ring_one_publishes_and_ring_two_runs_a_parameterised_effect_to_a_device_receipt() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "order.pay",
        1,
        vec![
            output(
                click(
                    "tap",
                    Some(json!({"$param": "target"})),
                    json!({"label": {"$param": "label"}}),
                    &[],
                ),
                "receipt",
                ValueType::Map,
            ),
            ret("done", json!({"$step": "tap"}), &["tap"]),
        ],
    );
    def.params = vec![
        param("target", ValueType::ObjectRef, true),
        param("label", ValueType::Text, true),
    ];
    def.returns = ValueType::Map;
    def.data_scope.services = vec!["shop".to_string()];
    def.data_scope.origins = vec!["https://shop.test".to_string()];
    publish(&mut runner, &author, def);

    // Only Ring 1 writes macros; Ring 2 calls them.
    let forged = definition("forged", 1, vec![ret("done", json!("x"), &[])]);
    assert!(matches!(
        runner.publish(Some(&reactor), forged, 0),
        Err(Reject::RingNotAllowed { .. })
    ));
    grant(&mut runner, reactor_handle, "order.pay", 1);
    let id = runner
        .invoke(
            &reactor,
            "order.pay",
            1,
            json!({"target": "obj-17", "label": "Pay"}),
            NOW,
        )
        .expect("Ring 2 holds use");

    let sinks = sinks();
    sinks.2.borrow_mut().objects.insert(
        "obj-17".to_string(),
        json!({"candidate": "c3", "x": 40, "y": 12}),
    );
    let mut steps = executor(
        &reactor,
        &runner,
        "order.pay",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.started, vec!["tap".to_string()]);
    assert_eq!(progress.outcome, None, "the receipt is not in yet");
    assert_eq!(sinks.2.borrow().queries, vec![json!("obj-17")]);
    {
        let device = sinks.0.borrow();
        assert_eq!(device.submitted.len(), 1);
        let submitted = &device.submitted[0];
        assert_eq!(submitted.op, "click");
        assert_eq!(
            submitted.target,
            Some(json!({"candidate": "c3", "x": 40, "y": 12})),
            "the effect goes to the candidate of this round"
        );
        assert_eq!(submitted.args, json!({"label": "Pay"}));
        assert_eq!(submitted.caller, reactor_handle);
        assert_eq!(submitted.scope.services, vec!["shop".to_string()]);
        assert!(!submitted.cancel.cancelled());
    }

    // The device applies it and answers with its receipt.
    let receipt = json!({"device": "applied", "op": "click"});
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(receipt.clone()));
    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(progress.outcome, Some(Outcome::Returned(receipt.clone())));
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Returned(receipt)),
        "the receipt reaches the calling round"
    );
    assert_eq!(host.executor().effects_in_flight(), 0);
    assert_eq!(runner.report(id).expect("report").counters.effects, 1);

    // A later pass neither submits again nor moves the delivered result.
    host.advance(&mut runner, id, NOW + 200).expect("advance");
    host.poll(&mut runner, NOW + 300);
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Returned(
            json!({"device": "applied", "op": "click"})
        ))
    );
}

// --------------------------------------------------------- permissions ----

#[test]
fn a_caller_without_hid_cannot_click_through_a_macro() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(Rights::SIGNAL | Rights::RUN);
    let def = definition(
        "widen",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            ret("done", json!("ok"), &["tap"]),
        ],
    );
    assert_eq!(
        def.required_rights,
        RightsSpec::new([Capability::Hid]),
        "the macro declares HID; the caller does not hold it"
    );
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "widen", 1);
    let id = runner
        .invoke(&reactor, "widen", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "widen",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(
        sinks.0.borrow().submitted.len(),
        0,
        "nothing reached the device"
    );
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Denied {
            missing: RightsSpec::new([Capability::Hid])
        })
    );
}

#[test]
fn a_step_outside_the_declared_scope_is_refused_before_publish() {
    let World {
        mut runner, author, ..
    } = world(rights());

    // A macro that declares more than its steps need.
    let mut wide = definition(
        "wide",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            ret("done", json!("ok"), &["tap"]),
        ],
    );
    wide.required_rights = RightsSpec::new([Capability::Hid, Capability::Tts]);
    assert_eq!(
        rejected(&mut runner, &author, wide),
        Reject::Invalid(Invalid::RequiredRightsMismatch {
            declared: RightsSpec::new([Capability::Hid, Capability::Tts]),
            union: RightsSpec::new([Capability::Hid]),
        })
    );

    // A step that needs a bit the macro does not declare.
    let mut narrow = definition(
        "narrow",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            ret("done", json!("ok"), &["tap"]),
        ],
    );
    narrow.required_rights = RightsSpec::default();
    assert_eq!(
        rejected(&mut runner, &author, narrow),
        Reject::Invalid(Invalid::RightsOutsideScope {
            step: "tap".into(),
            missing: Capability::Hid,
        })
    );

    // An action outside the effect scope.
    let outside = definition(
        "outside",
        1,
        vec![
            effect("type", "type", None, json!({}), &[]),
            ret("done", json!("ok"), &["type"]),
        ],
    );
    assert_eq!(
        rejected(&mut runner, &author, outside),
        Reject::Invalid(Invalid::EffectOutOfScope {
            step: "type".into(),
            op: "type".into(),
        })
    );
}

// ------------------------------------------------------------ revocation ----

/// Two clicks in a row: the first is submitted, the second waits for it.
fn two_clicks(id: &str, version: u32) -> MacroDef {
    definition(
        id,
        version,
        vec![
            click("first", None, json!({}), &[]),
            click("second", None, json!({}), &["first"]),
            ret("done", json!("ok"), &["second"]),
        ],
    )
}

/// A click, then a program call that waits for its receipt.
fn effect_then_call(id: &str, version: u32) -> MacroDef {
    definition(
        id,
        version,
        vec![
            click("first", None, json!({}), &[]),
            call("second", "predict", json!({}), &["first"]),
            ret("done", json!("ok"), &["second"]),
        ],
    )
}

#[test]
fn revoking_a_kernel_bit_stops_the_next_step_without_replaying_the_first() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("narrow", 1));
    grant(&mut runner, reactor_handle, "narrow", 1);
    let id = runner
        .invoke(&reactor, "narrow", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "narrow",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    // `revoke <Tn> hid` at the kernel: the caller's HID goes away while the
    // first effect is still with the device.
    assert!(
        cell.with(|kernel| kernel.revoke(None, reactor_handle, Rights::HID, |_, _, _| true))
            .expect("the kernel is free")
    );
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    let progress = host.poll(&mut runner, NOW + 100);

    assert_eq!(
        sinks.0.borrow().submitted.len(),
        1,
        "the step that needs HID must not be submitted"
    );
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Done(json!("first")),
        "the submitted step is not taken back"
    );
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Failed(StepFailure::Denied {
            missing: RightsSpec::new([Capability::Hid])
        })
    );
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );

    // Driving again replays nothing.
    host.advance(&mut runner, id, NOW + 200).expect("advance");
    host.poll(&mut runner, NOW + 300);
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
}

#[test]
fn a_tg_revocation_stops_the_next_step() {
    // The same revocation a model issues: `revoke <Tn> hid` through the
    // harness, while the first effect is still with the device.
    let mut kernel = Kernel::new(2);
    let operator_handle = kernel
        .register_in_ring(
            KernelRing::System,
            0,
            Rights::ALL,
            trigger(Target::Llm, Source::External),
        )
        .expect("register the operator");
    let reactor_handle = kernel
        .register_in_ring(
            KernelRing::Reactor,
            1,
            rights() | Rights::FIRE,
            trigger(Target::Llm, Source::External),
        )
        .expect("register the reactor");
    let mut harness = Harness::new(kernel);
    harness
        .allow(operator_handle, reactor_handle, "hid")
        .expect("the host roots the operator on hid");
    let mut operator = harness
        .kernel_mut()
        .trigger(operator_handle, Event::External, NOW, || true)
        .expect("emit the operator round");
    let reactor = harness
        .kernel_mut()
        .trigger(reactor_handle, Event::External, NOW, || true)
        .expect("emit the reactor round");
    assert!(harness.kernel().permits(reactor_handle, Rights::HID));

    let mut runner = MacroRunner::new();
    runner
        .publish_approved(two_clicks("order", 1), 0)
        .expect("the host publishes the macro");
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(&reactor, &runner, "order", 1, &sinks, Directory::new());
    {
        let cell = KernelCell::new(harness.kernel_mut());
        let mut host = steps.bind(cell);
        host.advance(&mut runner, id, NOW).expect("advance");
        assert_eq!(sinks.0.borrow().submitted.len(), 1);
    }

    let receipt = harness
        .tg(&mut operator, "revoke T2 hid", NOW + 50)
        .expect("the operator revokes hid");
    assert_eq!(receipt["ok"], json!(true));
    assert!(!harness.kernel().permits(reactor_handle, Rights::HID));
    assert!(
        harness.kernel().permits(reactor_handle, Rights::SIGNAL),
        "every other bit stays"
    );

    // The executor keeps its in-flight work across the kernel borrow.
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    let cell = KernelCell::new(harness.kernel_mut());
    let mut host = steps.bind(cell);
    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Failed(StepFailure::Denied {
            missing: RightsSpec::new([Capability::Hid])
        })
    );
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

#[test]
fn revoking_the_macro_grant_cancels_the_invocation_and_reaches_the_device() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("order", 1));
    let first = grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert!(!sinks.0.borrow().submitted[0].cancel.cancelled());

    let revoked = runner.revoke(None, first).expect("the host revokes use");
    assert_eq!(revoked, vec![first]);
    let progress = host.advance(&mut runner, id, NOW + 100).expect("advance");
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::GrantRevoked))
    );
    assert_eq!(
        sinks.0.borrow().submitted.len(),
        1,
        "nothing is submitted again"
    );
    assert!(
        sinks.0.borrow().submitted[0].cancel.cancelled(),
        "the effect already handed over learns of the cancellation"
    );
    assert_eq!(status(&runner, id, 0), StepStatus::Cancelled);
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::Aborted)
    );

    // A late receipt is recorded and changes nothing.
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("late")));
    host.poll(&mut runner, NOW + 200);
    assert_eq!(status(&runner, id, 0), StepStatus::Done(json!("late")));
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Cancelled(CancelReason::GrantRevoked))
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    // A fresh grant is a fresh record: the old invocation stays cancelled.
    let second = grant(&mut runner, reactor_handle, "order", 1);
    assert_ne!(first, second);
    host.advance(&mut runner, id, NOW + 300).expect("advance");
    host.poll(&mut runner, NOW + 400);
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Cancelled(CancelReason::GrantRevoked))
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
}

#[test]
fn a_grant_is_pinned_to_its_version_and_retiring_a_version_cancels_the_invocation() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("order", 1));
    publish(&mut runner, &author, two_clicks("order", 2));
    grant(&mut runner, reactor_handle, "order", 1);

    // The v1 grant opens v1 only.
    let reject = runner
        .invoke(&reactor, "order", 2, json!({}), NOW)
        .expect_err("a v1 grant must not open v2");
    assert!(matches!(reject, Reject::NotGranted { .. }), "{reject}");

    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use on v1");
    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    runner
        .retire(None, "order", 1, NOW + 100)
        .expect("the host retires v1");
    let progress = host.advance(&mut runner, id, NOW + 200).expect("advance");
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::Retired))
    );
    assert!(sinks.0.borrow().submitted[0].cancel.cancelled());
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    // A retired version accepts no new invocation.
    let reject = runner
        .invoke(&reactor, "order", 1, json!({}), NOW + 300)
        .expect_err("v1 is retired");
    assert!(matches!(reject, Reject::Retired { .. }), "{reject}");
}

#[test]
fn a_cancelled_calling_round_cancels_the_invocation() {
    // A program round carries a cancellation token; taking its RUN right away
    // cancels the round, and the invocation bound to it stops with it.
    let mut kernel = Kernel::new(2);
    install(&mut kernel);
    let agent = export(&mut kernel, "agent");
    let reactor_handle = kernel
        .register_in_ring(
            KernelRing::Reactor,
            0,
            rights() | Rights::FIRE,
            trigger(agent, Source::External),
        )
        .expect("register the reactor");
    let turn = kernel
        .trigger(reactor_handle, Event::External, NOW, || true)
        .expect("emit the reactor round");
    kernel
        .enqueue_program(Invocation { turn, event: 1 })
        .expect("queue the round");
    let reactor = kernel
        .next_program(17, NOW, |_| panic!("no round is cancelled"))
        .expect("the round runs")
        .turn;
    assert!(reactor.cancellation().is_some());

    let mut runner = MacroRunner::new();
    runner
        .publish_approved(two_clicks("round", 1), 0)
        .expect("the host publishes the macro");
    grant(&mut runner, reactor_handle, "round", 1);
    let id = runner
        .invoke(&reactor, "round", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(&reactor, &runner, "round", 1, &sinks, Directory::new());
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    assert!(
        cell.with(|kernel| kernel.revoke(None, reactor_handle, Rights::RUN, |_, _, _| true))
            .expect("the kernel is free")
    );
    let progress = host.advance(&mut runner, id, NOW + 100).expect("advance");
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::CallerCancelled))
    );
    assert_eq!(
        sinks.0.borrow().submitted.len(),
        1,
        "an unstarted step must not start"
    );
    assert!(sinks.0.borrow().submitted[0].cancel.cancelled());
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::Aborted)
    );
    cell.with(|kernel| {
        let _ = kernel.finish(reactor, Decision::Silent);
    })
    .expect("the kernel is free");
}

// ------------------------------------------- program, signal and model ----

#[test]
fn a_program_step_calls_a_function_with_the_callers_own_grant() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        predict_target,
        orders,
    } = world(rights());
    let mut def = definition(
        "predict",
        1,
        vec![
            output(
                call("ask", "predict", json!({"label": {"$param": "label"}}), &[]),
                "score",
                ValueType::Int,
            ),
            ret("done", json!({"$step": "ask"}), &["ask"]),
        ],
    );
    def.params = vec![param("label", ValueType::Text, true)];
    def.returns = ValueType::Int;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "predict", 1);

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "predict",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    let id = runner
        .invoke(&reactor, "predict", 1, json!({"label": "Pay"}), NOW)
        .expect("the caller holds use");
    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.started, vec!["ask".to_string()]);
    assert_eq!(progress.outcome, None, "the call has not answered yet");
    assert_eq!(host.executor().calls_in_flight(), 1);

    // The callee round is the host's to run.
    let rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0].kind, OutboundKind::Call);
    let ran = cell
        .with(|kernel| run_round(kernel, rounds.into_iter().next().unwrap(), Some(json!(42))))
        .expect("the kernel is free");
    assert_eq!(ran.step, "ask");
    assert_eq!(ran.args, Some(json!({"label": "Pay"})));
    assert_eq!(ran.sender, Some(reactor_handle));

    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(42))));
    assert_eq!(host.executor().calls_in_flight(), 0);
    assert_eq!(host.executor().outbound(), 0);

    // Without the caller's own grant on the function the kernel refuses it.
    assert!(
        cell.with(|kernel| kernel.set_call_grant(reactor_handle, predict_target, false))
            .expect("the kernel is free")
    );
    let refused = runner
        .invoke(&reactor, "predict", 1, json!({"label": "Pay"}), NOW + 200)
        .expect("the caller holds use");
    let progress = host
        .advance(&mut runner, refused, NOW + 200)
        .expect("advance");
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert!(matches!(
        status(&runner, refused, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
    ));
    assert_eq!(host.executor().calls_in_flight(), 0);
    assert_eq!(host.executor().outbound(), 0, "no round was started");
}

#[test]
fn a_signal_step_delivers_its_payload_with_the_kernel_authenticated_sender() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "notify",
        1,
        vec![
            signal("tell", "orders", json!({"why": {"$param": "label"}}), &[]),
            ret("done", json!("sent"), &["tell"]),
        ],
    );
    def.params = vec![param("label", ValueType::Text, true)];
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "notify", 1);
    let id = runner
        .invoke(&reactor, "notify", 1, json!({"label": "not found"}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "notify",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("sent"))));

    let rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0].kind, OutboundKind::Signal);
    let ran = cell
        .with(|kernel| run_round(kernel, rounds.into_iter().next().unwrap(), None))
        .expect("the kernel is free");
    assert_eq!(ran.kind, OutboundKind::Signal);
    assert_eq!(ran.payload, Some(json!({"why": "not found"})));
    assert_eq!(
        ran.sender,
        Some(reactor_handle),
        "the kernel wrote the sender"
    );
    assert_eq!(ran.caller, Some(reactor_handle));

    // A route the directory does not bind fails the step.
    let mut unbound = executor(&reactor, &runner, "notify", 1, &sinks, Directory::new());
    let mut host = unbound.bind(cell);
    let id = runner
        .invoke(
            &reactor,
            "notify",
            1,
            json!({"label": "not found"}),
            NOW + 100,
        )
        .expect("the caller holds use");
    let progress = host.advance(&mut runner, id, NOW + 100).expect("advance");
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
    ));
    assert_eq!(host.take_outbound().len(), 0);
}

#[test]
fn a_model_step_gets_a_tool_subset_without_tg_and_the_tighter_budget() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "decide",
        1,
        vec![
            output(
                ask(
                    "think",
                    json!({"question": {"$param": "label"}}),
                    &["search", "tg"],
                    vec![json!({"$param": "label"})],
                    &[],
                ),
                "answer",
                ValueType::Text,
            ),
            ret("done", json!({"$step": "think"}), &["think"]),
        ],
    );
    def.params = vec![param("label", ValueType::Text, true)];
    def.budget.max_model_rounds = 3;
    def.data_scope.services = vec!["shop".to_string()];
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "decide", 1);

    let sinks = sinks();
    let cell = KernelCell::new(&mut kernel);

    // The caller has less left than the macro allows.
    let mut steps = executor(
        &reactor,
        &runner,
        "decide",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_budget(ModelBudget {
        rounds: 1,
        wall_us: 200_000,
    });
    let mut host = steps.bind(cell.clone());
    let id = runner
        .invoke(&reactor, "decide", 1, json!({"label": "Pay"}), NOW)
        .expect("the caller holds use");
    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("answer"))));
    {
        let model = sinks.1.borrow();
        assert_eq!(model.calls.len(), 1);
        let call = &model.calls[0];
        assert_eq!(
            call.tools,
            vec!["search".to_string()],
            "tg is never offered"
        );
        assert_eq!(
            call.budget,
            ModelBudget {
                rounds: 1,
                wall_us: 200_000
            }
        );
        assert_eq!(call.prompt, json!({"question": "Pay"}));
        assert_eq!(call.inputs, vec![json!("Pay")]);
        assert_eq!(call.effort, Effort::Low);
        assert_eq!(call.caller, reactor_handle);
        assert_eq!(call.scope.services, vec!["shop".to_string()]);
    }

    // The macro allows less than the caller has left.
    let mut steps = executor(
        &reactor,
        &runner,
        "decide",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_budget(ModelBudget {
        rounds: 5,
        wall_us: 9_000_000,
    });
    let mut host = steps.bind(cell.clone());
    let id = runner
        .invoke(&reactor, "decide", 1, json!({"label": "Pay"}), NOW + 100)
        .expect("the caller holds use");
    host.advance(&mut runner, id, NOW + 100).expect("advance");
    assert_eq!(
        sinks.1.borrow().calls[1].budget,
        ModelBudget {
            rounds: 3,
            wall_us: 1_000_000
        }
    );

    // Nothing left on the caller's side: the step is refused, not run.
    let mut steps = executor(
        &reactor,
        &runner,
        "decide",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_budget(ModelBudget {
        rounds: 0,
        wall_us: 9_000_000,
    });
    let mut host = steps.bind(cell);
    let id = runner
        .invoke(&reactor, "decide", 1, json!({"label": "Pay"}), NOW + 200)
        .expect("the caller holds use");
    let progress = host.advance(&mut runner, id, NOW + 200).expect("advance");
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(sinks.1.borrow().calls.len(), 2, "no round was started");
}

// ------------------------------------------------- failure and budgets ----

#[test]
fn a_step_the_sink_refuses_skips_every_step_that_depends_on_it() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    sinks.0.borrow_mut().refuse(
        0,
        StepError::Rejected {
            detail: "the window is not focused".to_string(),
        },
    );
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected {
            detail: "the window is not focused".to_string()
        }))
    );
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::DependencyFailed {
            step: "first".to_string()
        })
    );
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 0);
}

#[test]
fn a_receipt_that_rejects_the_effect_skips_the_next_step() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    sinks.0.borrow_mut().settle(
        0,
        EffectOutcome::Rejected("the target moved away".to_string()),
    );
    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected {
            detail: "the target moved away".to_string()
        }))
    );
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::DependencyFailed {
            step: "first".to_string()
        })
    );
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
}

#[test]
fn an_uncertain_effect_is_reported_once_and_never_submitted_again() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    sinks.0.borrow_mut().settle(0, EffectOutcome::Uncertain);
    let progress = host.poll(&mut runner, NOW + 100);
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Uncertain { .. }))
    ));
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::DependencyFailed {
            step: "first".to_string()
        })
    );
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));

    // Neither a later pass nor a later receipt makes the executor try again.
    host.advance(&mut runner, id, NOW + 200).expect("advance");
    host.poll(&mut runner, NOW + 300);
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("late")));
    host.poll(&mut runner, NOW + 400);
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert_eq!(host.executor().effects_in_flight(), 0);
}

#[test]
fn an_exhausted_effect_budget_stops_the_invocation() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = two_clicks("order", 1);
    def.effects.max_effects = 1;
    def.budget.max_effects = 1;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Budget(BudgetKind::Effects)))
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::Aborted)
    );
}

#[test]
fn a_timeout_stops_the_invocation_and_replays_nothing() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = two_clicks("slow", 1);
    def.budget.max_wall_ms = 100;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "slow", 1);
    let id = runner
        .invoke(&reactor, "slow", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "slow",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    // Well past the wall-clock budget. A direct scheduler call needs the time
    // injected first and the host's own authority view.
    host.at(200_000);
    let progress = runner
        .advance(&host.authority(), &mut host, id, 200_000)
        .expect("advance");
    assert_eq!(progress.outcome, Some(Outcome::Failed(Failure::Timeout)));
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert!(sinks.0.borrow().submitted[0].cancel.cancelled());

    // The effect the sink still holds is not submitted again, and its late
    // receipt does not move the result.
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("late")));
    host.poll(&mut runner, 200_100);
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert_eq!(runner.outcome(id), Some(&Outcome::Failed(Failure::Timeout)));
}

#[test]
fn cancelling_stops_every_step_that_has_not_started() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, two_clicks("cancel", 1));
    grant(&mut runner, reactor_handle, "cancel", 1);
    let id = runner
        .invoke(&reactor, "cancel", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "cancel",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    runner
        .cancel(id, CancelReason::Host, NOW + 100)
        .expect("cancel");
    let progress = host.advance(&mut runner, id, NOW + 200).expect("advance");
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::Host))
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 1);
    assert!(sinks.0.borrow().submitted[0].cancel.cancelled());
    assert_eq!(status(&runner, id, 0), StepStatus::Cancelled);
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Skipped(SkipReason::Aborted)
    );
    assert_eq!(
        status(&runner, id, 2),
        StepStatus::Skipped(SkipReason::Aborted)
    );
}

// ---------------------------------------------------- target resolution ----

/// One click on whatever the caller points at, then the receipt.
fn click_on(id: &str, version: u32, target: Value, ty: ValueType) -> MacroDef {
    let mut def = definition(
        id,
        version,
        vec![
            output(
                click("tap", Some(target), json!({}), &[]),
                "receipt",
                ValueType::Map,
            ),
            ret("done", json!({"$step": "tap"}), &["tap"]),
        ],
    );
    def.params = vec![param("target", ty, true)];
    def.returns = ValueType::Map;
    def
}

#[test]
fn a_vanished_object_fails_the_step() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(
        &mut runner,
        &author,
        click_on("tap", 1, json!({"$param": "target"}), ValueType::ObjectRef),
    );
    grant(&mut runner, reactor_handle, "tap", 1);
    let id = runner
        .invoke(&reactor, "tap", 1, json!({"target": "obj-17"}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "tap",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Failed { .. }))
    ));
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 0);
    assert_eq!(sinks.2.borrow().queries, vec![json!("obj-17")]);
}

#[test]
fn an_expired_tracking_reference_fails_the_step() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(
        &mut runner,
        &author,
        click_on("tap", 1, json!({"$param": "target"}), ValueType::ObjectRef),
    );
    grant(&mut runner, reactor_handle, "tap", 1);
    let id = runner
        .invoke(&reactor, "tap", 1, json!({"target": "track-9"}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    sinks.2.borrow_mut().stale.push("track-9".to_string());
    let mut steps = executor(
        &reactor,
        &runner,
        "tap",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
    ));
    assert_eq!(sinks.0.borrow().submitted.len(), 0);
}

#[test]
fn an_empty_collection_fails_the_step_instead_of_skipping_it() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "tap",
        1,
        vec![
            output(
                click(
                    "tap",
                    Some(json!({"$set": {"kind": "button", "in": {"$param": "pool"}}})),
                    json!({}),
                    &[],
                ),
                "receipt",
                ValueType::Map,
            ),
            ret("done", json!({"$step": "tap"}), &["tap"]),
        ],
    );
    def.params = vec![param("pool", ValueType::List, true)];
    def.returns = ValueType::Map;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "tap", 1);
    let id = runner
        .invoke(&reactor, "tap", 1, json!({"pool": ["a", "b"]}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "tap",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert!(
        matches!(
            status(&runner, id, 0),
            StepStatus::Failed(StepFailure::Host(StepError::Failed { .. }))
        ),
        "an empty set is a failed resolution, not a quiet skip: {:?}",
        status(&runner, id, 0)
    );
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(sinks.0.borrow().submitted.len(), 0);
}

#[test]
fn resolution_never_falls_back_to_an_earlier_position() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "twice",
        1,
        vec![
            click("first", Some(json!({"$param": "target"})), json!({}), &[]),
            click(
                "second",
                Some(json!({"$param": "target"})),
                json!({}),
                &["first"],
            ),
            ret("done", json!("ok"), &["second"]),
        ],
    );
    def.params = vec![param("target", ValueType::ObjectRef, true)];
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "twice", 1);
    let id = runner
        .invoke(&reactor, "twice", 1, json!({"target": "obj-17"}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    sinks.2.borrow_mut().objects.insert(
        "obj-17".to_string(),
        json!({"candidate": "c3", "x": 40, "y": 12}),
    );
    let mut steps = executor(
        &reactor,
        &runner,
        "twice",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(sinks.0.borrow().submitted.len(), 1);

    // The first click took the object out of the scene.
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    sinks.2.borrow_mut().objects.remove("obj-17");
    let progress = host.poll(&mut runner, NOW + 100);

    assert_eq!(
        sinks.2.borrow().queries,
        vec![json!("obj-17"), json!("obj-17")],
        "the second step resolves again, against the scene as it is now"
    );
    assert!(matches!(
        status(&runner, id, 1),
        StepStatus::Failed(StepFailure::Host(StepError::Failed { .. }))
    ));
    assert!(
        matches!(
            progress.outcome,
            Some(Outcome::Failed(Failure::Unreachable { .. }))
        ),
        "{:?}",
        progress.outcome
    );
    assert_eq!(
        sinks.0.borrow().submitted.len(),
        1,
        "nothing was submitted at the position of the earlier round"
    );
}

// ---------------------------------------------------------------- host ----

#[test]
fn an_effect_then_a_program_step_succeeds_under_the_documented_loop() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, effect_then_call("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);

    // Tick one: the effect is handed to the device.
    {
        let mut host = steps.bind(cell.clone());
        host.advance(&mut runner, id, NOW).expect("advance");
        assert!(host.take_outbound().is_empty());
        assert_eq!(sinks.0.borrow().submitted.len(), 1);
    }
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!({"device": "applied"})));

    // Tick two: settling the effect starts the call, so `poll` leaves a round
    // behind as well. It is taken after `poll`, run, and its answer settled.
    let mut host = steps.bind(cell.clone());
    let progress = host.poll(&mut runner, NOW + 100);
    assert_eq!(progress.started, vec!["second".to_string()]);
    assert_eq!(status(&runner, id, 1), StepStatus::Running);
    let rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1, "the round `poll` started is not lost");
    assert_eq!(rounds[0].kind, OutboundKind::Call);
    assert!(!rounds[0].cancellation.cancelled());
    let ran = cell
        .with(|kernel| run_round(kernel, rounds.into_iter().next().unwrap(), Some(json!(42))))
        .expect("the kernel is free");
    assert_eq!(ran.step, "second");
    assert_eq!(ran.args, Some(json!({})));

    let progress = host.poll(&mut runner, NOW + 200);
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("ok"))));
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Done(json!({"device": "applied"})),
        "the receipt is in the round"
    );
    assert_eq!(status(&runner, id, 1), StepStatus::Done(json!(42)));
    drop(host);
    steps.into_outbound().expect("every round was taken");
}

#[test]
fn a_round_nobody_took_waits_in_the_executor() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, effect_then_call("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);

    {
        let mut host = steps.bind(cell.clone());
        host.advance(&mut runner, id, NOW).expect("advance");
        assert!(host.take_outbound().is_empty());
    }
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));

    // The host takes the rounds of `advance` but forgets those of `poll`, and
    // drops the binding at the end of the tick.
    {
        let mut host = steps.bind(cell.clone());
        host.poll(&mut runner, NOW + 100);
    }
    assert_eq!(steps.outbound(), 1, "the round waits for the host");
    assert_eq!(
        status(&runner, id, 1),
        StepStatus::Running,
        "nothing was failed behind the host's back"
    );

    // The next tick still gets it, and the call succeeds.
    let mut host = steps.bind(cell.clone());
    let rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1);
    cell.with(|kernel| run_round(kernel, rounds.into_iter().next().unwrap(), Some(json!(7))))
        .expect("the kernel is free");
    host.poll(&mut runner, NOW + 200);
    assert_eq!(runner.outcome(id), Some(&Outcome::Returned(json!("ok"))));
    assert_eq!(status(&runner, id, 1), StepStatus::Done(json!(7)));
    drop(host);
    steps.into_outbound().expect("every round was taken");
}

#[test]
fn closing_an_executor_with_untaken_rounds_is_an_error_not_an_uncertain_step() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, effect_then_call("order", 1));
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);

    let mut host = steps.bind(cell.clone());
    host.advance(&mut runner, id, NOW).expect("advance");
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    host.poll(&mut runner, NOW + 100);
    drop(host);

    // The step did not turn uncertain because a round was dropped: the
    // executor says what is left.
    assert_eq!(status(&runner, id, 1), StepStatus::Running);
    let error = steps
        .into_outbound()
        .expect_err("the round was never taken");
    assert_eq!(error.0.len(), 1);
    assert_eq!(
        error.to_string(),
        "1 round(s) the kernel started for macro steps were never taken"
    );

    // Handed back, the round is the host's to fail: the executor is gone, so
    // there is no reply channel left to answer into.
    let round = error.0.into_iter().next().unwrap();
    assert_eq!(round.kind, OutboundKind::Call);
    let inflight = cell
        .with(|kernel| {
            kernel.fail(round.turn);
            kernel
                .state(predict)
                .expect("the function instance is live")
                .parts()
                .inflight
        })
        .expect("the kernel is free");
    assert_eq!(inflight, 0, "the kernel holds nothing for it");
}

#[test]
fn borrowed_sinks_are_accepted() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let def = definition(
        "order",
        1,
        vec![
            click("only", None, json!({}), &[]),
            ret("done", json!("ok"), &["only"]),
        ],
    );
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let (mut device, mut model, mut scene) =
        (Device::default(), Model::default(), Scene::default());
    let def = runner.get("order", 1).expect("published").def.clone();
    let mut steps = StepExecutor::new(&reactor, def, &mut device, &mut model, &mut scene)
        .with_directory(directory(predict, orders));
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(host.executor().effects().submitted.len(), 1);
    host.executor_mut()
        .effects_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    host.poll(&mut runner, NOW + 100);
    assert_eq!(status(&runner, id, 0), StepStatus::Done(json!("first")));
    drop(host);
    drop(steps);
    assert_eq!(device.submitted.len(), 1);
    assert_eq!(model.calls.len(), 0);
}

// ------------------------------------------- review findings D2 to D5 ----

#[test]
fn a_signal_step_may_only_declare_a_bool_output() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "notify",
        1,
        vec![
            output(
                signal("tell", "orders", json!({}), &[]),
                "answer",
                ValueType::Text,
            ),
            ret("done", json!({"$step": "tell"}), &["tell"]),
        ],
    );
    def.returns = ValueType::Text;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "notify", 1);
    let id = runner
        .invoke(&reactor, "notify", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "notify",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert!(
        matches!(
            status(&runner, id, 0),
            StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
        ),
        "{:?}",
        status(&runner, id, 0)
    );
    assert_eq!(
        host.take_outbound().len(),
        0,
        "nothing is sent for a step that cannot answer in its declared type"
    );
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

#[test]
fn a_signal_step_with_a_bool_output_answers_true() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "notify",
        1,
        vec![
            output(
                signal("tell", "orders", json!({}), &[]),
                "delivered",
                ValueType::Bool,
            ),
            ret("done", json!({"$step": "tell"}), &["tell"]),
        ],
    );
    def.returns = ValueType::Bool;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "notify", 1);
    let id = runner
        .invoke(&reactor, "notify", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "notify",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(true))));
    let rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0].kind, OutboundKind::Signal);
    cell.with(|kernel| run_round(kernel, rounds.into_iter().next().unwrap(), None))
        .expect("the kernel is free");
}

#[test]
fn a_model_step_gets_what_the_invocation_has_left() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "decide",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            output(
                ask("think", json!("one"), &[], vec![], &["tap"]),
                "first",
                ValueType::Text,
            ),
            output(
                ask("again", json!("two"), &[], vec![], &["think"]),
                "second",
                ValueType::Text,
            ),
            ret("done", json!({"$step": "again"}), &["again"]),
        ],
    );
    def.budget.max_model_rounds = 3;
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "decide", 1);
    let id = runner
        .invoke(&reactor, "decide", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "decide",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_budget(ModelBudget {
        rounds: 5,
        wall_us: 9_000_000,
    });
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    // The first model round starts 400 ms into a one-second invocation.
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("applied")));
    let progress = host.poll(&mut runner, NOW + 400_000);
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("answer"))));

    let model = sinks.1.borrow();
    assert_eq!(model.calls.len(), 2);
    assert_eq!(
        model.calls[0].budget,
        ModelBudget {
            rounds: 3,
            wall_us: 600_000
        },
        "the first round may still start three, in the 600 ms that are left"
    );
    assert_eq!(
        model.calls[1].budget,
        ModelBudget {
            rounds: 2,
            wall_us: 600_000
        },
        "the second round is one model round into the budget"
    );
}

#[test]
fn cancelling_an_invocation_cancels_the_call_round_it_started() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    publish(&mut runner, &author, effect_then_call("order", 1));
    let first = grant(&mut runner, reactor_handle, "order", 1);
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    let mut steps = executor(
        &reactor,
        &runner,
        "order",
        1,
        &sinks,
        directory(predict, orders),
    );
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell.clone());

    host.advance(&mut runner, id, NOW).expect("advance");
    sinks
        .0
        .borrow_mut()
        .settle(0, EffectOutcome::Applied(json!("first")));
    host.poll(&mut runner, NOW + 100);
    let mut rounds = host.take_outbound();
    assert_eq!(rounds.len(), 1);
    let round = rounds.pop().unwrap();
    assert!(!round.cancellation.cancelled());
    let token = round
        .turn
        .cancellation()
        .expect("a program round has a token");

    // The host queued the callee on its program and has not run it yet.
    cell.with(|kernel| {
        kernel
            .enqueue_program(Invocation {
                turn: round.turn,
                event: 7,
            })
            .expect("the callee is queued");
    })
    .expect("the kernel is free");

    // The grant goes away: the round the call started is cancelled with it.
    runner.revoke(None, first).expect("the host revokes use");
    host.poll(&mut runner, NOW + 200);
    assert!(token.cancelled(), "the callee round is cancelled");
    assert!(round.cancellation.cancelled());
    let mut dropped = Vec::new();
    let next = cell
        .with(|kernel| kernel.next_program(17, NOW + 200, |event| dropped.push(event)))
        .expect("the kernel is free");
    assert!(next.is_none(), "the kernel drops the queued round");
    assert_eq!(dropped, vec![7]);
    assert!(matches!(
        status(&runner, id, 1),
        StepStatus::Failed(StepFailure::Host(StepError::Uncertain { .. }))
    ));
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Cancelled(CancelReason::GrantRevoked))
    );
}

#[test]
fn a_kernel_that_is_lent_out_refuses_a_second_borrow() {
    let mut kernel = Kernel::new(1);
    let handle = kernel.register(0, Rights::ALL).expect("register");
    let cell = KernelCell::new(&mut kernel);
    let (nested_read, nested_write, vouch) = cell
        .with(|inner| {
            // The kernel is lent out: a nested borrow is refused at once.
            let nested_read = cell.read(|_| ()).is_err();
            let nested_write = cell.with(|_| ()).is_err();
            let vouch = cell.permits(handle, Rights::FIRE);
            assert!(inner.permits(handle, Rights::FIRE));
            (nested_read, nested_write, vouch)
        })
        .expect("the kernel is free");
    assert!(
        nested_read && nested_write,
        "a lent kernel is never waited for"
    );
    assert!(!vouch, "a lent kernel vouches for nothing");
    assert!(
        cell.read(|inner| inner.permits(handle, Rights::FIRE))
            .expect("the kernel is free")
    );
}

#[test]
fn a_route_check_that_borrows_the_kernel_fails_the_step_instead_of_deadlocking() {
    let World {
        kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    // The policy callbacks are long-lived, so the cell they reach for has to
    // be one a long-lived host could hold: a kernel that outlives the test.
    let kernel: &'static mut Kernel = Box::leak(Box::new(kernel));
    publish(
        &mut runner,
        &author,
        definition(
            "ask",
            1,
            vec![
                call("ask", "predict", json!({}), &[]),
                ret("done", json!("ok"), &["ask"]),
            ],
        ),
    );
    publish(
        &mut runner,
        &author,
        definition(
            "notify",
            1,
            vec![
                signal("tell", "orders", json!({}), &[]),
                ret("done", json!("sent"), &["tell"]),
            ],
        ),
    );
    grant(&mut runner, reactor_handle, "ask", 1);
    grant(&mut runner, reactor_handle, "notify", 1);

    let sinks = sinks();
    let cell = KernelCell::new(kernel);

    // The kernel calls the route check with the kernel lent out.
    let probe = cell.clone();
    let mut steps = executor(
        &reactor,
        &runner,
        "ask",
        1,
        &sinks,
        directory(predict, orders),
    )
    .allow_routes(move |_, _| {
        probe
            .read(|kernel| kernel.permits(reactor_handle, Rights::SIGNAL))
            .unwrap_or(false)
    });
    let mut host = steps.bind(cell.clone());
    let id = runner
        .invoke(&reactor, "ask", 1, json!({}), NOW)
        .expect("the caller holds use");
    host.advance(&mut runner, id, NOW).expect("advance");
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
    ));
    assert_eq!(host.executor().calls_in_flight(), 0);
    assert_eq!(host.take_outbound().len(), 0);
    drop(host);

    // The same for the admission check of a signal.
    let probe = cell.clone();
    let mut steps = executor(
        &reactor,
        &runner,
        "notify",
        1,
        &sinks,
        directory(predict, orders),
    )
    .admit_rounds(move || probe.read(|_| ()).is_ok());
    let mut host = steps.bind(cell);
    let id = runner
        .invoke(&reactor, "notify", 1, json!({}), NOW + 100)
        .expect("the caller holds use");
    host.advance(&mut runner, id, NOW + 100).expect("advance");
    assert!(matches!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected { .. }))
    ));
    assert_eq!(host.take_outbound().len(), 0);
}

// ---------------------------------------------------------- data scope ----

fn declared_scope() -> DataScope {
    DataScope {
        services: vec!["shop".to_string(), "bank".to_string()],
        origins: vec![
            "https://shop.test".to_string(),
            "https://bank.test".to_string(),
        ],
        denied_origins: Vec::new(),
        read_only: false,
        max_bytes: Some(1_000),
    }
}

fn caller_scope() -> DataScope {
    DataScope {
        services: vec!["shop".to_string(), "mail".to_string()],
        origins: vec![
            "https://shop.test".to_string(),
            "https://mail.test".to_string(),
        ],
        denied_origins: vec!["https://mail.test".to_string()],
        read_only: true,
        max_bytes: Some(400),
    }
}

/// What the two scopes above allow together.
fn effective_scope() -> DataScope {
    DataScope {
        services: vec!["shop".to_string()],
        origins: vec!["https://shop.test".to_string()],
        denied_origins: vec!["https://mail.test".to_string()],
        read_only: true,
        max_bytes: Some(400),
    }
}

#[test]
fn the_scope_intersection_is_a_whitelist() {
    let declared = declared_scope();
    let caller = caller_scope();
    let effective = intersect_scope(&declared, &caller);
    assert_eq!(effective, effective_scope());
    assert!(scope_within(&effective, &declared));
    assert!(scope_within(&effective, &caller));
    assert!(!scope_within(&declared, &effective));

    // Wider answers are outside: write access, no ceiling, another origin.
    assert!(!scope_within(
        &DataScope {
            read_only: false,
            ..effective.clone()
        },
        &effective
    ));
    assert!(!scope_within(
        &DataScope {
            max_bytes: None,
            ..effective.clone()
        },
        &effective
    ));
    assert!(!scope_within(
        &DataScope {
            origins: vec!["https://bank.test".to_string()],
            ..effective.clone()
        },
        &effective
    ));
    assert!(!scope_within(
        &DataScope {
            denied_origins: Vec::new(),
            ..effective.clone()
        },
        &effective
    ));

    // An origin either side denies stays denied.
    let denying = DataScope {
        denied_origins: vec!["https://shop.test".to_string()],
        ..caller.clone()
    };
    assert_eq!(
        intersect_scope(&declared, &denying).origins,
        Vec::<String>::new()
    );
}

#[test]
fn a_step_acts_under_the_macro_scope_intersected_with_the_callers_scope() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "tap",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            ret("done", json!("ok"), &["tap"]),
        ],
    );
    def.data_scope = declared_scope();
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "tap", 1);
    let id = runner
        .invoke(&reactor, "tap", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    // The device is told what the caller may touch as well, and intersects
    // again: the answer stays the same.
    sinks
        .0
        .borrow_mut()
        .caller_scopes
        .insert(reactor_handle, caller_scope());
    let mut steps = executor(
        &reactor,
        &runner,
        "tap",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_scope(caller_scope());
    assert_eq!(steps.declared_caller_scope(), Some(&caller_scope()));
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    host.advance(&mut runner, id, NOW).expect("advance");
    let device = sinks.0.borrow();
    assert_eq!(device.submitted.len(), 1);
    assert_eq!(
        device.submitted[0].scope,
        effective_scope(),
        "the sink is handed the intersection, not the macro's scope"
    );
    assert_eq!(device.submitted[0].used, effective_scope());
}

#[test]
fn a_sink_that_answers_with_a_wider_scope_fails_the_step() {
    let World {
        mut kernel,
        mut runner,
        author,
        reactor,
        reactor_handle,
        predict,
        orders,
        ..
    } = world(rights());
    let mut def = definition(
        "tap",
        1,
        vec![
            click("tap", None, json!({}), &[]),
            ret("done", json!("ok"), &["tap"]),
        ],
    );
    def.data_scope = declared_scope();
    publish(&mut runner, &author, def);
    grant(&mut runner, reactor_handle, "tap", 1);
    let id = runner
        .invoke(&reactor, "tap", 1, json!({}), NOW)
        .expect("the caller holds use");

    let sinks = sinks();
    sinks.0.borrow_mut().widen = true;
    let mut steps = executor(
        &reactor,
        &runner,
        "tap",
        1,
        &sinks,
        directory(predict, orders),
    )
    .caller_scope(caller_scope());
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);

    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(
        status(&runner, id, 0),
        StepStatus::Failed(StepFailure::Host(StepError::Rejected {
            detail: "the sink answered with a data scope wider than the step may use".to_string()
        }))
    );
    assert_eq!(
        sinks.0.borrow().submitted.len(),
        0,
        "a sink that decides first has not acted"
    );
    assert_eq!(host.executor().effects_in_flight(), 0);
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}
