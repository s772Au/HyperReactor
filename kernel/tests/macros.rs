//! Macro system: definitions, validation, version-pinned grants and step
//! scheduling. Every test drives the runner with a scripted host; nothing here
//! touches a device, a model or a clock of its own.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::contract::perm::Level;
use hyperreactor_kernel::entries::{Access, Builtin, Entry};
use hyperreactor_kernel::macros::{
    ArgError, BranchStep, BudgetKind, CancelReason, Capability, CmpOp, EffectRequest, EffectStep,
    Failure, Invalid, MacroBudget, MacroDef, MacroLifetime, MacroRunner, ModelRequest, ModelStep,
    Outcome, OutputSpec, ParamSpec, Predicate, Principal, ProgramRequest, ProgramStep, Reject,
    ResolvedTarget, ReturnStep, RightsSpec, SignalRequest, SignalStep, SkipReason, Step, StepBody,
    StepError, StepFailure, StepHost, StepStatus, StepTicket, Submission, TargetRequest,
    ValueTemplate, ValueType, intrinsic_rights,
};
use hyperreactor_kernel::programs::{Limits, Policy};
use hyperreactor_kernel::triggers::{Event, Source, Target, Trigger};
use hyperreactor_kernel::{Handle, Kernel, Rights, Ring as KernelRing, Turn};
use serde_json::{Value, json};

#[path = "test_helpers/macro_fixtures.rs"]
mod macro_fixtures;

use macro_fixtures::{after, definition, param};

// ---------------------------------------------------------------- host ----

#[derive(Clone, Debug)]
enum Reply {
    Done(Value),
    Accept,
    Refuse(StepError),
}

#[derive(Default)]
struct Host {
    replies: HashMap<String, Reply>,
    targets: HashMap<String, Result<Option<ResolvedTarget>, StepError>>,
    effects: Vec<EffectRequest>,
    programs: Vec<ProgramRequest>,
    signals: Vec<SignalRequest>,
    models: Vec<ModelRequest>,
    queries: Vec<Value>,
    submitted: Vec<String>,
}

impl Host {
    fn reply(mut self, step: &str, reply: Reply) -> Self {
        self.replies.insert(step.to_string(), reply);
        self
    }

    fn defer(self, step: &str) -> Self {
        self.reply(step, Reply::Accept)
    }

    fn target(mut self, step: &str, reply: Result<Option<ResolvedTarget>, StepError>) -> Self {
        self.targets.insert(step.to_string(), reply);
        self
    }

    fn answer(&self, step: &str) -> Result<Submission, StepError> {
        match self.replies.get(step) {
            Some(Reply::Done(value)) => Ok(Submission::Done(value.clone())),
            Some(Reply::Accept) => Ok(Submission::Accepted),
            Some(Reply::Refuse(error)) => Err(error.clone()),
            None => Ok(Submission::Done(json!("ok"))),
        }
    }

    fn count(&self, step: &str) -> usize {
        self.submitted.iter().filter(|id| id.as_str() == step).count()
    }

    /// Every ticket the host holds, in submission order.
    fn tickets(&self) -> Vec<StepTicket> {
        self.effects
            .iter()
            .map(|request| request.ticket)
            .chain(self.programs.iter().map(|request| request.ticket))
            .chain(self.signals.iter().map(|request| request.ticket))
            .chain(self.models.iter().map(|request| request.ticket))
            .collect()
    }
}

impl StepHost for Host {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError> {
        let step = request.step.clone();
        self.submitted.push(step.clone());
        self.effects.push(request);
        self.answer(&step)
    }

    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError> {
        let step = request.step.clone();
        self.submitted.push(step.clone());
        self.programs.push(request);
        self.answer(&step)
    }

    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError> {
        let step = request.step.clone();
        self.submitted.push(step.clone());
        self.signals.push(request);
        self.answer(&step)
    }

    fn model(&mut self, request: ModelRequest) -> Result<Submission, StepError> {
        let step = request.step.clone();
        self.submitted.push(step.clone());
        self.models.push(request);
        self.answer(&step)
    }

    fn resolve_target(
        &mut self,
        request: TargetRequest,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        self.queries.push(request.query.clone());
        match self.targets.get(&request.step) {
            Some(Ok(target)) => Ok(target.clone()),
            Some(Err(error)) => Err(error.clone()),
            None => Ok(Some(ResolvedTarget {
                value: json!({"reference": "resolved"}),
            })),
        }
    }
}

/// A host that never answers a model round, exactly like the default trait
/// implementation.
#[derive(Default)]
struct NoModelHost {
    inner: Host,
}

impl StepHost for NoModelHost {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError> {
        self.inner.effect(request)
    }
    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError> {
        self.inner.program(request)
    }
    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError> {
        self.inner.signal(request)
    }
    fn resolve_target(
        &mut self,
        request: TargetRequest,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        self.inner.resolve_target(request)
    }
}

// ---------------------------------------------------------- definitions ----

fn effect(id: &str, op: &str, deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::new([if op == "speak" {
            Capability::Tts
        } else {
            Capability::Hid
        }]),
        body: StepBody::Effect(EffectStep {
            op: op.to_string(),
            target: None,
            args: ValueTemplate::new(json!({})),
            resources: vec![if op == "speak" { "voice" } else { "pointer" }.to_string()],
            high_risk: false,
        }),
    }
}

fn effect_on(id: &str, op: &str, target: Value, deps: &[&str]) -> Step {
    let mut step = effect(id, op, deps);
    if let StepBody::Effect(body) = &mut step.body {
        body.target = Some(ValueTemplate::new(target));
    }
    step
}

fn program(id: &str, function: &str, deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::new([Capability::Run, Capability::Signal]),
        body: StepBody::Program(ProgramStep {
            program: "P17".to_string(),
            function: function.to_string(),
            args: ValueTemplate::new(json!({})),
        }),
    }
}

fn signal(id: &str, route: Value, deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::new([Capability::Signal]),
        body: StepBody::Signal(SignalStep {
            route: ValueTemplate::new(route),
            payload: ValueTemplate::new(json!({})),
        }),
    }
}

fn branch(id: &str, predicate: Predicate, then: &[&str], otherwise: &[&str], deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::default(),
        body: StepBody::Branch(BranchStep {
            predicate,
            then: after(then),
            otherwise: after(otherwise),
        }),
    }
}

fn model(id: &str, prompt: Value, deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::new([Capability::Inference]),
        body: StepBody::Model(ModelStep {
            prompt: ValueTemplate::new(prompt),
            effort: hyperreactor_kernel::inference::Effort::Low,
            tools: vec!["tg".to_string()],
            inputs: Vec::new(),
        }),
    }
}

fn ret(id: &str, value: Value, deps: &[&str]) -> Step {
    Step {
        id: id.to_string(),
        after: after(deps),
        output: None,
        rights: RightsSpec::default(),
        body: StepBody::Return(ReturnStep {
            value: ValueTemplate::new(value),
        }),
    }
}

// -------------------------------------------------------------- callers ----

fn trigger_config() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: 10_000_000,
        max_fires: 64.try_into().unwrap(),
        policy: None,
    }
}

fn caller(
    kernel: &mut Kernel,
    slot: usize,
    ring: KernelRing,
    rights: Rights,
    now: u64,
) -> (Handle, Turn) {
    let handle = kernel
        .register_in_ring(ring, slot, rights | Rights::FIRE, trigger_config())
        .expect("register the caller");
    let turn = kernel
        .trigger(handle, Event::External, now, || true)
        .expect("emit a round");
    (handle, turn)
}

/// A Ring 1 author and a Ring 2 reactor, both with every bit a macro may need.
fn world() -> (Kernel, MacroRunner, Handle, Turn, Handle, Turn) {
    let mut kernel = Kernel::new(4);
    let all = Rights::HID | Rights::TTS | Rights::SIGNAL | Rights::RUN | Rights::INFERENCE;
    let (author_handle, author) = caller(&mut kernel, 0, KernelRing::Supervisor, all, 1_000);
    let (reactor_handle, reactor) = caller(&mut kernel, 1, KernelRing::Reactor, all, 1_000);
    (kernel, MacroRunner::new(), author_handle, author, reactor_handle, reactor)
}

/// Publish as the host, which also approves a high-risk scope.
fn publish(runner: &mut MacroRunner, def: MacroDef) {
    runner
        .publish_approved(def, 0)
        .unwrap_or_else(|error| panic!("publish: {error}"));
}

// ------------------------------------------------------------ validation ----

fn rejected(def: MacroDef, caller: Option<&Turn>) -> Reject {
    let mut runner = MacroRunner::new();
    let result = runner.publish(caller, def, 0);
    let reject = result.expect_err("the definition must be refused");
    assert!(
        runner.registry().is_empty(),
        "a refused definition must leave no record, got {reject}"
    );
    reject
}

fn invalid(def: MacroDef) -> Invalid {
    match rejected(def, None) {
        Reject::Invalid(reason) => reason,
        other => panic!("expected a validation failure, got {other}"),
    }
}

#[test]
fn duplicate_parameter_is_refused() {
    let mut def = definition("dup", 1, vec![ret("done", json!("x"), &[])]);
    def.params = vec![param("target", ValueType::Text, false), param("target", ValueType::Int, false)];
    assert_eq!(invalid(def), Invalid::DuplicateParam("target".into()));
}

#[test]
fn default_of_the_wrong_type_is_refused() {
    let mut def = definition("defaults", 1, vec![ret("done", json!("x"), &[])]);
    def.params = vec![ParamSpec {
        name: "count".into(),
        ty: ValueType::Int,
        required: false,
        default: Some(json!("three")),
        description: String::new(),
    }];
    assert_eq!(
        invalid(def),
        Invalid::DefaultType {
            param: "count".into(),
            declared: ValueType::Int
        }
    );
}

#[test]
fn a_parameter_that_may_carry_an_object_has_no_default() {
    for ty in [
        ValueType::ObjectRef,
        ValueType::List,
        ValueType::Map,
        ValueType::Any,
    ] {
        let mut def = definition("default", 1, vec![ret("done", json!("x"), &[])]);
        def.params = vec![ParamSpec {
            name: "target".into(),
            ty,
            required: false,
            default: Some(json!({"id": 17})),
            description: String::new(),
        }];
        assert_eq!(
            invalid(def),
            Invalid::DefaultNotAllowed {
                param: "target".into(),
                ty
            },
            "a {ty:?} parameter must not carry a default"
        );
    }
}

#[test]
fn dependency_cycle_is_refused() {
    let def = definition(
        "cycle",
        1,
        vec![
            effect("a", "click", &["b"]),
            effect("b", "click", &["a"]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    assert!(matches!(invalid(def), Invalid::StepCycle { .. }));
}

#[test]
fn unknown_step_reference_is_refused() {
    let def = definition(
        "unknown",
        1,
        vec![effect("a", "click", &["ghost"]), ret("done", json!("x"), &["a"])],
    );
    assert_eq!(
        invalid(def),
        Invalid::UnknownStep {
            step: "a".into(),
            reference: "ghost".into()
        }
    );
}

#[test]
fn a_branch_naming_an_unknown_step_is_refused() {
    for (then, otherwise) in [(vec!["ghost"], vec![]), (vec![], vec!["ghost"]), (vec!["a"], vec!["ghost"])] {
        let def = definition(
            "ghostbranch",
            1,
            vec![
                effect("a", "click", &[]),
                branch(
                    "decide",
                    Predicate::Exists {
                        value: ValueTemplate::new(json!(true)),
                    },
                    &then,
                    &otherwise,
                    &["a"],
                ),
                ret("done", json!("x"), &["decide"]),
            ],
        );
        assert_eq!(
            invalid(def),
            Invalid::UnknownStep {
                step: "decide".into(),
                reference: "ghost".into()
            }
        );
    }
}

#[test]
fn duplicate_step_id_is_refused() {
    let def = definition(
        "dupstep",
        1,
        vec![effect("a", "click", &[]), effect("a", "click", &[]), ret("done", json!("x"), &[])],
    );
    assert_eq!(invalid(def), Invalid::DuplicateStep("a".into()));
}

#[test]
fn action_outside_the_effect_scope_is_refused() {
    let def = definition(
        "scope",
        1,
        vec![effect("a", "type", &[]), ret("done", json!("x"), &["a"])],
    );
    assert_eq!(
        invalid(def),
        Invalid::EffectOutOfScope {
            step: "a".into(),
            op: "type".into()
        }
    );
}

#[test]
fn an_action_the_kernel_cannot_bind_is_refused() {
    let def = definition(
        "unknownop",
        1,
        vec![
            effect("a", "teleport", &[]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    assert_eq!(
        invalid(def),
        Invalid::UnknownAction {
            step: "a".into(),
            op: "teleport".into()
        }
    );
}

#[test]
fn resource_outside_the_effect_scope_is_refused() {
    let mut step = effect("a", "click", &[]);
    if let StepBody::Effect(body) = &mut step.body {
        body.resources = vec!["keyboard".into()];
    }
    let def = definition("resource", 1, vec![step, ret("done", json!("x"), &["a"])]);
    assert_eq!(
        invalid(def),
        Invalid::ResourceOutOfScope {
            step: "a".into(),
            resource: "keyboard".into()
        }
    );
}

#[test]
fn an_effect_without_a_resource_is_refused() {
    let mut step = effect("a", "click", &[]);
    if let StepBody::Effect(body) = &mut step.body {
        body.resources.clear();
    }
    let def = definition("noresource", 1, vec![step, ret("done", json!("x"), &["a"])]);
    assert!(matches!(
        invalid(def),
        Invalid::ResourceOutOfScope { step, .. } if step == "a"
    ));
}

#[test]
fn step_rights_outside_the_declared_scope_are_refused() {
    let mut def = definition(
        "rights",
        1,
        vec![effect("a", "speak", &[]), ret("done", json!("x"), &["a"])],
    );
    def.required_rights = RightsSpec::new([Capability::Hid]);
    assert_eq!(
        invalid(def),
        Invalid::RightsOutsideScope {
            step: "a".into(),
            missing: Capability::Tts
        }
    );
}

#[test]
fn a_step_without_its_intrinsic_rights_is_refused() {
    // An effect that declares no permission bit at all would let a caller with
    // no device bit run it.
    let mut step = effect("a", "click", &[]);
    step.rights = RightsSpec::default();
    let def = definition("empty", 1, vec![step, ret("done", json!("x"), &["a"])]);
    assert_eq!(
        invalid(def),
        Invalid::RightsMissing {
            step: "a".into(),
            missing: Capability::Hid
        }
    );

    // A program step must declare `run`, a signal step `signal`, a model step
    // `inference`.
    for (step, missing) in [
        (program("p", "predict", &[]), Capability::Run),
        (signal("s", json!("orders"), &[]), Capability::Signal),
        (model("m", json!("what now"), &[]), Capability::Inference),
    ] {
        let mut step = step;
        step.rights = RightsSpec::default();
        let step_id = step.id.clone();
        let mut def = definition("kind", 1, vec![step, ret("done", json!("x"), &[])]);
        def.budget.max_model_rounds = 1;
        assert_eq!(
            invalid(def),
            Invalid::RightsMissing {
                step: step_id,
                missing
            }
        );
    }
    // A program call signals its Trigger as well as running it: declaring only
    // RUN still misses SIGNAL.
    let mut only_run = program("p", "predict", &[]);
    only_run.rights = RightsSpec::new([Capability::Run]);
    let def = definition("kind", 1, vec![only_run, ret("done", json!("x"), &["p"])]);
    assert_eq!(
        invalid(def),
        Invalid::RightsMissing {
            step: "p".to_string(),
            missing: Capability::Signal,
        }
    );
}

#[test]
fn required_rights_must_equal_the_union_of_the_steps() {
    let mut def = definition(
        "union",
        1,
        vec![effect("a", "click", &[]), ret("done", json!("x"), &["a"])],
    );
    // One bit more than any step needs.
    def.required_rights = RightsSpec::new([Capability::Hid, Capability::Tts]);
    assert!(matches!(
        invalid(def),
        Invalid::RequiredRightsMismatch { .. }
    ));
}

#[test]
fn the_action_table_matches_the_kernel_builtins() {
    for builtin in Builtin::ALL {
        let name = builtin.name();
        let expected = RightsSpec::new(
            Capability::ALL
                .iter()
                .copied()
                .filter(|bit| builtin.rights().contains(bit.rights())),
        );
        let table = intrinsic_rights(name)
            .unwrap_or_else(|| panic!("`{name}` is missing from the action table"));
        assert!(
            table.covers(&expected) && expected.covers(&table),
            "`{name}`: table {table:?}, kernel {expected:?}"
        );
    }
    // The device-adapter spellings of `docs/ARCHITECTURE.md` section 7.
    for op in [
        "click", "dblclick", "fill", "press", "key_down", "key_up", "hold_key", "hold_button",
        "move", "drag", "scroll", "hover", "focus", "virtual_click",
    ] {
        assert!(intrinsic_rights(op).is_some(), "`{op}` is missing");
    }
}

#[test]
fn fixed_observation_target_is_refused() {
    // The canonical spellings, the review's seven bypasses and a few more.
    let targets = [
        json!({"object_id": 17}),
        json!({"$id": "obj-17"}),
        json!({"x": 10, "y": 20}),
        json!({"$set": {"kind": "button"}, "object_id": 3}),
        json!({"observation": 5, "hint": {"$param": "p"}}),
        json!({"obs": 5, "hint": {"$param": "p"}}),
        json!({"where": {"index": 5}, "hint": {"$param": "p"}}),
        json!({"$set": {"observation": 5}}),
        json!({"$set": {"query": "observation=5"}}),
        json!([5, {"$param": "p"}]),
        json!({"$set": {"kind": "button", "nth": 2}}),
        json!({"$set": [{"kind": "button"}, 3]}),
        json!({"$set": {"node_id": {"$param": "p"}}}),
        json!({"$set": {"label": "Pay 3"}}),
        json!({"$param": "p", "object_id": 4}),
        json!("observation-5"),
        json!(5),
        json!({"$step.ok": "p"}),
    ];
    for target in targets {
        let mut def = definition(
            "fixed",
            1,
            vec![
                effect_on("a", "click", target.clone(), &[]),
                ret("done", json!("x"), &["a"]),
            ],
        );
        def.params = vec![param("p", ValueType::Map, false)];
        let reason = invalid(def);
        assert!(
            matches!(
                reason,
                Invalid::FixedTarget { .. } | Invalid::BadTemplate { .. }
            ),
            "target {target} must be refused, got {reason}"
        );
    }
}

#[test]
fn a_parameter_default_cannot_smuggle_an_observation() {
    // The review's seventh bypass: a target parameter whose default carries an
    // id. The parameter rule refuses it before the step is even looked at.
    let mut def = definition(
        "smuggle",
        1,
        vec![
            effect_on("a", "click", json!({"$param": "target"}), &[]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    def.params = vec![ParamSpec {
        name: "target".into(),
        ty: ValueType::Map,
        required: false,
        default: Some(json!({"id": 17})),
        description: String::new(),
    }];
    assert_eq!(
        invalid(def),
        Invalid::DefaultNotAllowed {
            param: "target".into(),
            ty: ValueType::Map
        }
    );
}

#[test]
fn a_target_parameter_must_be_a_position_an_object_or_a_collection() {
    let mut def = definition(
        "targettype",
        1,
        vec![
            effect_on("a", "click", json!({"$param": "target"}), &[]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    def.params = vec![param("target", ValueType::Text, true)];
    assert!(matches!(invalid(def), Invalid::TargetType { .. }));

    // `$set` may only read collection parameters.
    let mut def = definition(
        "settype",
        1,
        vec![
            effect_on("a", "click", json!({"$set": {"label": {"$param": "label"}}}), &[]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    def.params = vec![param("label", ValueType::Text, true)];
    assert!(matches!(invalid(def), Invalid::TargetType { .. }));

    // A target parameter carries no default either.
    let mut def = definition(
        "targetdefault",
        1,
        vec![
            effect_on("a", "click", json!({"$param": "at"}), &[]),
            ret("done", json!("x"), &["a"]),
        ],
    );
    def.params = vec![ParamSpec {
        name: "at".into(),
        ty: ValueType::Point,
        required: false,
        default: Some(json!({"x": 1, "y": 2})),
        description: String::new(),
    }];
    assert_eq!(
        invalid(def),
        Invalid::TargetParamWithDefault {
            step: "a".into(),
            param: "at".into()
        }
    );
}

#[test]
fn dynamic_target_is_accepted() {
    for target in [
        json!({"$param": "at"}),
        json!({"$set": {"kind": "button", "where": {"$param": "filter"}}}),
    ] {
        let mut def = definition(
            "dynamic",
            1,
            vec![
                effect_on("a", "click", target.clone(), &[]),
                ret("done", json!("x"), &["a"]),
            ],
        );
        def.params = vec![
            param("at", ValueType::Point, false),
            param("filter", ValueType::Map, false),
        ];
        let mut runner = MacroRunner::new();
        runner
            .publish(None, def, 0)
            .unwrap_or_else(|error| panic!("target {target} must be accepted: {error}"));
        assert_eq!(runner.registry().len(), 1);
    }
}

#[test]
fn model_step_without_a_budget_is_refused() {
    let mut def = definition(
        "model",
        1,
        vec![model("ask", json!("what now"), &[]), ret("done", json!("x"), &["ask"])],
    );
    assert_eq!(
        invalid(def.clone()),
        Invalid::ModelStepWithoutBudget { step: "ask".into() }
    );
    def.budget.max_model_rounds = 1;
    let mut runner = MacroRunner::new();
    assert!(runner.publish(None, def, 0).is_ok());
}

#[test]
fn model_step_in_a_ring_two_macro_is_refused() {
    let mut def = definition(
        "modelring",
        1,
        vec![model("ask", json!("what now"), &[]), ret("done", json!("x"), &["ask"])],
    );
    def.ring = Ring::Reactor;
    def.budget.max_model_rounds = 1;
    assert_eq!(
        invalid(def),
        Invalid::ModelStepInReactor { step: "ask".into() }
    );
}

#[test]
fn ring_two_may_not_publish() {
    let (_kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition("ring2", 1, vec![ret("done", json!("x"), &[])]);
    let reject = runner
        .publish(Some(&reactor), def, 0)
        .expect_err("Ring 2 must not publish");
    assert!(matches!(reject, Reject::RingNotAllowed { .. }), "{reject}");
    assert!(runner.registry().is_empty());

    // Ring 1 may not raise a macro above its own Ring either.
    let mut higher = definition("ring0", 1, vec![ret("done", json!("x"), &[])]);
    higher.ring = Ring::System;
    let reject = runner
        .publish(Some(&author), higher, 0)
        .expect_err("Ring 1 must not publish a Ring 0 macro");
    assert!(matches!(reject, Reject::RingNotAllowed { .. }), "{reject}");
    assert!(runner.registry().is_empty());

    // The host may.
    let ok = definition("ring0", 1, vec![ret("done", json!("x"), &[])]);
    assert!(runner.publish(None, ok, 0).is_ok());
    let _ = reactor_handle;
}

fn high_risk(id: &str) -> MacroDef {
    let mut def = definition(
        id,
        1,
        vec![effect("a", "click", &[]), ret("done", json!("x"), &["a"])],
    );
    def.effects.allow_high_risk = true;
    if let StepBody::Effect(body) = &mut def.steps[0].body {
        body.high_risk = true;
    }
    def
}

#[test]
fn only_the_host_or_an_authorized_ring_zero_approves_a_high_risk_scope() {
    let (mut kernel, mut runner, _, author, _, _) = world();
    let (system_handle, system) = caller(
        &mut kernel,
        2,
        KernelRing::System,
        Rights::HID | Rights::SIGNAL | Rights::RUN,
        1_000,
    );

    // Ring 1 can never approve, and there is no flag it could hand itself.
    let reject = runner
        .publish(Some(&author), high_risk("pay"), 0)
        .expect_err("Ring 1 must not approve a high-risk scope");
    assert!(matches!(reject, Reject::HighRiskUnapproved { .. }), "{reject}");
    assert!(runner.registry().is_empty());

    // A Ring 0 Trigger is not an approver until the host says so.
    let reject = runner
        .publish(Some(&system), high_risk("pay"), 0)
        .expect_err("an unauthorized Ring 0 Trigger must not approve");
    assert!(matches!(reject, Reject::HighRiskUnapproved { .. }), "{reject}");
    assert!(runner.registry().is_empty());

    assert!(runner.set_approver(Principal::Trigger(system_handle), true));
    assert!(runner.publish(Some(&system), high_risk("pay"), 0).is_ok());

    // The host approves by publishing without a caller.
    assert!(runner.publish_approved(high_risk("pay2"), 0).is_ok());

    // A high-risk step outside a scope that allows it is refused outright.
    let mut outside = definition(
        "pay3",
        1,
        vec![effect("a", "click", &[]), ret("done", json!("x"), &["a"])],
    );
    if let StepBody::Effect(body) = &mut outside.steps[0].body {
        body.high_risk = true;
    }
    let reject = runner
        .publish(Some(&system), outside, 0)
        .expect_err("a high-risk step outside the scope must be refused");
    assert!(matches!(
        reject,
        Reject::Invalid(Invalid::HighRiskOutsideScope { .. })
    ));

    // Revoking the approval takes the authority away again.
    assert!(runner.set_approver(Principal::Trigger(system_handle), false));
    let reject = runner
        .publish(Some(&system), high_risk("pay4"), 0)
        .expect_err("a revoked approver must not approve");
    assert!(matches!(reject, Reject::HighRiskUnapproved { .. }), "{reject}");
}

#[test]
fn return_type_must_match_the_declaration() {
    let mut def = definition("ret", 1, vec![ret("done", json!("text"), &[])]);
    def.returns = ValueType::Int;
    assert_eq!(
        invalid(def),
        Invalid::ReturnType {
            declared: ValueType::Int,
            found: ValueType::Text
        }
    );

    // A return step is mandatory, and exactly one.
    let none = definition("noret", 1, vec![effect("a", "click", &[])]);
    assert_eq!(invalid(none), Invalid::NoReturn);
    let two = definition(
        "tworet",
        1,
        vec![ret("one", json!(1), &[]), ret("two", json!(2), &[])],
    );
    assert_eq!(invalid(two), Invalid::AmbiguousReturn { count: 2 });
}

#[test]
fn a_literal_point_may_be_returned() {
    let mut def = definition("point", 1, vec![ret("done", json!({"x": 1, "y": 2}), &[])]);
    def.returns = ValueType::Point;
    let mut runner = MacroRunner::new();
    assert!(runner.publish(None, def, 0).is_ok());
}

#[test]
fn a_budget_of_zero_for_a_kind_in_use_is_refused() {
    let mut def = definition(
        "budget",
        1,
        vec![effect("a", "click", &[]), ret("done", json!("x"), &["a"])],
    );
    def.budget.max_effects = 0;
    assert_eq!(
        invalid(def.clone()),
        Invalid::BudgetMissing {
            field: "max_effects",
            steps: 1
        }
    );
    def.budget.max_effects = 8;
    def.effects.max_effects = 0;
    assert_eq!(
        invalid(def.clone()),
        Invalid::BudgetMissing {
            field: "max_effects",
            steps: 1
        }
    );

    let mut programs = definition(
        "programbudget",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("x"), &["p"])],
    );
    programs.budget.max_program_calls = 0;
    assert_eq!(
        invalid(programs),
        Invalid::BudgetMissing {
            field: "max_program_calls",
            steps: 1
        }
    );

    // A kind the macro does not use may leave its budget at zero.
    let mut signal_only = definition(
        "signalonly",
        1,
        vec![signal("s", json!("orders"), &[]), ret("done", json!("x"), &["s"])],
    );
    signal_only.budget.max_effects = 0;
    signal_only.budget.max_program_calls = 0;
    let mut runner = MacroRunner::new();
    assert!(runner.publish(None, signal_only, 0).is_ok());

    // `max_steps` is never zero.
    let mut steps = definition("steps", 1, vec![ret("done", json!("x"), &[])]);
    steps.budget.max_steps = 0;
    assert_eq!(invalid(steps), Invalid::BadBudget { field: "max_steps" });
}

#[test]
fn reading_a_step_without_an_output_is_refused() {
    let step = program("p", "predict", &[]);
    let def = definition(
        "nooutput",
        1,
        vec![step, ret("done", json!({"$step": "p"}), &[])],
    );
    assert_eq!(
        invalid(def),
        Invalid::StepWithoutOutput {
            step: "done".into(),
            reference: "p".into()
        }
    );
}

#[test]
fn set_placeholder_outside_a_target_is_refused() {
    let step = signal("s", json!({"$set": {"kind": "button"}}), &[]);
    let def = definition("set", 1, vec![step, ret("done", json!("x"), &["s"])]);
    assert!(matches!(invalid(def), Invalid::BadTemplate { .. }));
}

#[test]
fn definition_survives_a_json_round_trip() {
    let mut def = definition(
        "round",
        3,
        vec![
            effect_on("a", "click", json!({"$param": "at"}), &[]),
            program("p", "predict", &["a"]),
            signal("s", json!("orders"), &["p"]),
            branch(
                "b",
                Predicate::Cmp {
                    op: CmpOp::Eq,
                    left: ValueTemplate::new(json!({"$step.ok": "p"})),
                    right: ValueTemplate::new(json!(true)),
                },
                &["notify"],
                &["retry"],
                &["p"],
            ),
            signal("notify", json!("done"), &[]),
            program("retry", "reset", &[]),
            ret("done", json!({"$step": "p"}), &["b"]),
        ],
    );
    def.params = vec![ParamSpec {
        name: "at".into(),
        ty: ValueType::Point,
        required: true,
        default: None,
        description: "where to click".into(),
    }];
    def.steps[1].output = Some(OutputSpec {
        name: "prediction".into(),
        ty: ValueType::Map,
    });
    def.returns = ValueType::Map;
    def.budget.max_model_rounds = 1;
    let encoded = serde_json::to_value(&def).expect("encode");
    let decoded: MacroDef = serde_json::from_value(encoded.clone()).expect("decode");
    assert_eq!(decoded, def);
    assert_eq!(serde_json::to_value(&decoded).expect("re-encode"), encoded);
    hyperreactor_kernel::macros::compile(&decoded)
        .unwrap_or_else(|error| panic!("compile: {error}"));

    // Unknown fields are refused rather than silently dropped.
    let mut hostile = encoded.clone();
    hostile["steps"][0]["body"]["url"] = json!("https://bad.invalid/");
    assert!(serde_json::from_value::<MacroDef>(hostile).is_err());
}

// ------------------------------------------------------- grants & versions ----

#[test]
fn a_grant_is_pinned_to_one_version() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let v1 = definition(
        "order",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("v1"), &["p"])],
    );
    let v2 = definition(
        "order",
        2,
        vec![program("p", "reset", &[]), ret("done", json!("v2"), &["p"])],
    );
    assert!(runner.publish(Some(&author), v1, 0).is_ok());
    assert!(runner.publish(Some(&author), v2, 0).is_ok());

    runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 0)
        .expect("grant v1");

    // The new version inherits nothing.
    let reject = runner
        .invoke(&reactor, "order", 2, json!({}), 1_000)
        .expect_err("a v1 grant must not open v2");
    assert!(matches!(reject, Reject::NotGranted { .. }), "{reject}");

    let mut host = Host::default();
    let id = runner.invoke(&reactor, "order", 1, json!({}), 1_000).expect("v1 is granted");
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("v1"))));
}

#[test]
fn the_grant_ring_comes_from_the_registry() {
    let (mut kernel, mut runner, author_handle, author, reactor_handle, reactor) = world();
    let mut ring0 = definition("sys", 1, vec![ret("done", json!("ok"), &[])]);
    ring0.ring = Ring::System;
    // Ring 1 may not raise a macro above itself, but the host may publish it.
    assert!(runner.publish(Some(&author), ring0.clone(), 0).is_err());
    assert!(runner.publish_approved(ring0, 0).is_ok());
    publish(&mut runner, definition("plain", 1, vec![ret("done", json!("ok"), &[])]));

    // A Ring 2 issuer holds no management on anything.
    let reject = runner
        .grant(
            Some(&reactor),
            Principal::Trigger(reactor_handle),
            "plain",
            1,
            Level::Use,
            0,
        )
        .expect_err("a Ring 2 issuer holds no management");
    assert!(matches!(reject, Reject::Grant(_)), "{reject}");

    // The Ring a grant is checked against is read from the registry: there is
    // no argument through which an issuer could claim a different one, so a
    // Ring 1 issuer cannot manage the Ring 0 macro.
    let (system_handle, system_turn) = caller(
        &mut kernel,
        2,
        KernelRing::System,
        Rights::HID | Rights::SIGNAL | Rights::RUN,
        1_000,
    );
    // A Ring 0 Trigger may publish a Ring 1 macro; it does not thereby manage it.
    assert!(
        runner
            .publish(
                Some(&system_turn),
                definition("sys2", 1, vec![ret("done", json!("ok"), &[])]),
                0
            )
            .is_ok()
    );
    let reject = runner
        .grant(
            Some(&author),
            Principal::Trigger(system_handle),
            "sys",
            1,
            Level::Use,
            0,
        )
        .expect_err("Ring 1 may not manage a Ring 0 macro");
    assert!(matches!(reject, Reject::Grant(_)), "{reject}");
    // Even a direct call into the store reads the registry: there is no ring
    // argument any more, and an unknown macro is refused.
    let mut registry = hyperreactor_kernel::macros::Registry::new();
    let mut store = hyperreactor_kernel::macros::GrantStore::new();
    let mut ring0 = definition("sys", 1, vec![ret("done", json!("ok"), &[])]);
    ring0.ring = Ring::System;
    registry.publish_approved(ring0, 0).unwrap();
    let reject = store.grant(
        hyperreactor_kernel::macros::Grantor::trigger(author_handle, Ring::Supervisor),
        Principal::Trigger(system_handle),
        "sys",
        1,
        Level::Use,
        &registry,
        0,
    );
    assert!(matches!(
        reject,
        Err(hyperreactor_kernel::macros::GrantDenied::RingDirection { .. })
    ));
    let reject = store.grant(
        hyperreactor_kernel::macros::Grantor::host(),
        Principal::Trigger(system_handle),
        "ghost",
        1,
        Level::Use,
        &registry,
        0,
    );
    assert!(matches!(
        reject,
        Err(hyperreactor_kernel::macros::GrantDenied::UnknownMacro { .. })
    ));
}

#[test]
fn revoking_upstream_invalidates_downstream() {
    let (_kernel, mut runner, author_handle, author, reactor_handle, reactor) = world();
    let def = definition("order", 1, vec![ret("done", json!("ok"), &[])]);
    assert!(runner.publish(Some(&author), def, 0).is_ok());

    let manage = runner
        .grant(None, Principal::Trigger(author_handle), "order", 1, Level::Manage, 0)
        .expect("host grants manage");
    let use_grant = runner
        .grant(
            Some(&author),
            Principal::Trigger(reactor_handle),
            "order",
            1,
            Level::Use,
            0,
        )
        .expect("the author passes on use");
    assert!(runner.invoke(&reactor, "order", 1, json!({}), 1_000).is_ok());

    // The holder cannot revoke what it did not issue, and cannot authorize itself.
    let reject = runner
        .revoke(Some(&reactor), use_grant)
        .expect_err("only the issuer may revoke");
    assert!(matches!(reject, Reject::Grant(_)), "{reject}");
    let reject = runner
        .grant(
            Some(&reactor),
            Principal::Trigger(reactor_handle),
            "order",
            1,
            Level::Use,
            0,
        )
        .expect_err("a Trigger cannot authorize itself");
    assert!(matches!(reject, Reject::Grant(_)), "{reject}");
    // A Trigger without management may not issue anything.
    let reject = runner
        .grant(
            Some(&reactor),
            Principal::Trigger(author_handle),
            "order",
            1,
            Level::Use,
            0,
        )
        .expect_err("no management, no grant");
    assert!(matches!(reject, Reject::Grant(_)), "{reject}");

    let revoked = runner.revoke(None, manage).expect("the host revokes the root");
    assert_eq!(revoked.len(), 2, "the downstream grant dies with its upstream");
    let reject = runner
        .invoke(&reactor, "order", 1, json!({}), 1_000)
        .expect_err("the downstream grant is dead");
    assert!(matches!(reject, Reject::NotGranted { .. }), "{reject}");
}

#[test]
fn revoking_a_grant_cancels_an_invocation_in_flight() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "order",
        1,
        vec![
            program("p", "predict", &[]),
            signal("s", json!("orders"), &["p"]),
            ret("done", json!("ok"), &["s"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    let grant = runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("p");
    let id = runner.invoke(&reactor, "order", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("p"), 1);

    runner.revoke(None, grant).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 2_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Cancelled(CancelReason::GrantRevoked)));
    assert_eq!(host.count("s"), 0, "an unstarted step must not start");
    assert_eq!(host.count("p"), 1, "a submitted step is not submitted again");

    let report = runner.report(id).unwrap();
    assert!(matches!(
        report.steps[1].status,
        StepStatus::Skipped(SkipReason::Aborted)
    ));
    assert_eq!(report.steps[0].status, StepStatus::Cancelled);
}

#[test]
fn retiring_a_version_cancels_an_invocation_in_flight() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "order",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("ok"), &["p"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("p");
    let id = runner.invoke(&reactor, "order", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();

    runner.retire(None, "order", 1, 2_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 2_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Cancelled(CancelReason::Retired)));
    assert_eq!(host.count("p"), 1);

    // A retired version accepts no new invocation and no new grant.
    let reject = runner.invoke(&reactor, "order", 1, json!({}), 3_000).unwrap_err();
    assert!(matches!(reject, Reject::Retired { .. }), "{reject}");
    let reject = runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 3_000)
        .unwrap_err();
    assert!(matches!(reject, Reject::Retired { .. }), "{reject}");
}

#[test]
fn retiring_needs_a_manage_grant() {
    let (_kernel, mut runner, author_handle, author, reactor_handle, reactor) = world();
    let def = definition("order", 1, vec![ret("done", json!("ok"), &[])]);
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 0)
        .unwrap();

    // The publisher is not a manager just because it published.
    let reject = runner
        .retire(Some(&author), "order", 1, 1_000)
        .expect_err("no manage grant, no retirement");
    assert!(matches!(reject, Reject::NotRetirable { .. }), "{reject}");
    // A holder of `use` cannot retire either.
    let reject = runner
        .retire(Some(&reactor), "order", 1, 1_000)
        .expect_err("use is not manage");
    assert!(matches!(reject, Reject::NotRetirable { .. }), "{reject}");
    assert!(runner.get("order", 1).is_some_and(|entry| !entry.is_retired()));

    runner
        .grant(None, Principal::Trigger(author_handle), "order", 1, Level::Manage, 0)
        .unwrap();
    assert!(runner.retire(Some(&author), "order", 1, 2_000).is_ok());
}

#[test]
fn regranting_does_not_revive_an_old_invocation() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "order",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("ok"), &["p"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    let first = runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("p");
    let old = runner.invoke(&reactor, "order", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, old, 1_000).unwrap();
    runner.revoke(None, first).unwrap();
    let progress = runner.advance(&kernel, &mut host, old, 1_500).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Cancelled(CancelReason::GrantRevoked)));

    // A fresh grant is a fresh record with a fresh token.
    let second = runner
        .grant(None, Principal::Trigger(reactor_handle), "order", 1, Level::Use, 2_000)
        .unwrap();
    assert_ne!(first, second);
    let new = runner.invoke(&reactor, "order", 1, json!({}), 2_000).unwrap();
    assert_ne!(old, new);

    // The old invocation stays cancelled and its step is never re-submitted.
    runner.advance(&kernel, &mut host, old, 2_500).unwrap();
    assert_eq!(
        runner.outcome(old),
        Some(&Outcome::Cancelled(CancelReason::GrantRevoked))
    );
    assert_eq!(host.count("p"), 1);

    let progress = runner.advance(&kernel, &mut host, new, 2_500).unwrap();
    assert_eq!(progress.started, vec!["p".to_string()]);
}

#[test]
fn a_ring_two_caller_only_sees_what_it_was_granted() {
    let (_kernel, mut runner, author_handle, author, reactor_handle, reactor) = world();
    for (id, version) in [("granted", 1), ("hidden", 1)] {
        let def = definition(id, version, vec![ret("done", json!("ok"), &[])]);
        assert!(runner.publish(Some(&author), def, 0).is_ok());
    }
    runner
        .grant(None, Principal::Trigger(reactor_handle), "granted", 1, Level::Use, 0)
        .unwrap();

    let visible = runner.list_visible(Some(&reactor));
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, "granted");

    let author_view = runner.list_visible(Some(&author));
    assert_eq!(author_view.len(), 2, "the publisher sees what it manages");
    assert_eq!(runner.list_visible(None).len(), 2, "the host sees everything");
    let _ = author_handle;
}

// -------------------------------------------------------------- scheduling ----

#[test]
fn dependencies_run_in_order_and_independent_steps_run_together() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "graph",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &[]),
            program("c", "predict", &["a", "b"]),
            ret("done", json!("ok"), &["c"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "graph", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("a").defer("b").defer("c");
    let id = runner.invoke(&reactor, "graph", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.started, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(host.count("c"), 0, "a dependent step waits for both parents");

    // Settling one parent is not enough.
    let ticket = host.programs[0].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(1)), 1_100)
        .unwrap();
    assert!(progress.started.is_empty());
    assert_eq!(host.count("c"), 0);

    let ticket = host.programs[1].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(2)), 1_200)
        .unwrap();
    assert_eq!(progress.started, vec!["c".to_string()]);

    let ticket = host.programs[2].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(3)), 1_300)
        .unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("ok"))));
    assert!(runner.is_settled(id).unwrap());
}

#[test]
fn a_branch_takes_exactly_one_side() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "branch",
        1,
        vec![
            program("check", "predict", &[]),
            branch(
                "decide",
                Predicate::Cmp {
                    op: CmpOp::Gt,
                    left: ValueTemplate::new(json!({"$step": "check"})),
                    right: ValueTemplate::new(json!({"$param": "threshold"})),
                },
                &["fast"],
                &["slow"],
                &["check"],
            ),
            signal("fast", json!("fast"), &[]),
            signal("slow", json!("slow"), &[]),
            ret("done", json!({"$step.ok": "fast"}), &["decide"]),
        ],
    );
    def.params = vec![param("threshold", ValueType::Int, true)];
    def.returns = ValueType::Bool;
    def.steps[0].output = Some(OutputSpec {
        name: "score".into(),
        ty: ValueType::Int,
    });
    runner
        .publish(Some(&author), def, 0)
        .unwrap_or_else(|error| panic!("publish: {error}"));
    runner
        .grant(None, Principal::Trigger(reactor_handle), "branch", 1, Level::Use, 0)
        .unwrap();

    // Above the threshold: the `then` side runs.
    let mut host = Host::default().reply("check", Reply::Done(json!(9)));
    let id = runner
        .invoke(&reactor, "branch", 1, json!({"threshold": 5}), 1_000)
        .unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(true))));
    assert_eq!(host.count("fast"), 1);
    assert_eq!(host.count("slow"), 0);
    let report = runner.report(id).unwrap();
    assert!(matches!(
        report.steps[3].status,
        StepStatus::Skipped(SkipReason::BranchNotTaken { .. })
    ));

    // Below the threshold: the `otherwise` side runs.
    let mut host = Host::default().reply("check", Reply::Done(json!(1)));
    let id = runner
        .invoke(&reactor, "branch", 1, json!({"threshold": 5}), 2_000)
        .unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 2_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(false))));
    assert_eq!(host.count("fast"), 0);
    assert_eq!(host.count("slow"), 1);
}

#[test]
fn a_failed_step_skips_everything_that_depends_on_it() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "fail",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &["a"]),
            program("c", "predict", &[]),
            ret("done", json!("ok"), &["b", "c"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "fail", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().reply(
        "a",
        Reply::Refuse(StepError::Failed {
            detail: "no target".into(),
        }),
    );
    let id = runner.invoke(&reactor, "fail", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("b"), 0, "a dependent step is skipped");
    assert_eq!(host.count("c"), 1, "an independent step still runs");
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
    let report = runner.report(id).unwrap();
    assert!(matches!(
        report.steps[1].status,
        StepStatus::Skipped(SkipReason::DependencyFailed { .. })
    ));
    assert!(matches!(
        report.steps[0].status,
        StepStatus::Failed(StepFailure::Host(StepError::Failed { .. }))
    ));
}

#[test]
fn an_exhausted_budget_stops_the_invocation() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "budget",
        1,
        vec![
            effect("a", "click", &[]),
            effect("b", "click", &["a"]),
            ret("done", json!("ok"), &["b"]),
        ],
    );
    def.budget.max_effects = 1;
    def.effects.max_effects = 1;
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "budget", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default();
    let id = runner.invoke(&reactor, "budget", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("a"), 1);
    assert_eq!(host.count("b"), 0);
    assert_eq!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Budget(BudgetKind::Effects)))
    );
}

#[test]
fn max_steps_is_enforced_at_run_time() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "steps",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &[]),
            ret("done", json!("ok"), &["a", "b"]),
        ],
    );
    // Fewer steps may start than the macro declares.
    def.budget.max_steps = 2;
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "steps", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default();
    let id = runner.invoke(&reactor, "steps", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("a"), 1);
    assert_eq!(host.count("b"), 1);
    assert_eq!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Budget(BudgetKind::Steps)))
    );
}

#[test]
fn a_timeout_stops_the_invocation() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "slow",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &["a"]),
            ret("done", json!("ok"), &["b"]),
        ],
    );
    def.budget.max_wall_ms = 100;
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "slow", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("a");
    let id = runner.invoke(&reactor, "slow", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("a"), 1);

    // Well past the wall-clock budget.
    let progress = runner.advance(&kernel, &mut host, id, 200_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Failed(Failure::Timeout)));
    assert_eq!(host.count("b"), 0);

    // A late answer is recorded but changes nothing.
    let ticket = host.programs[0].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(1)), 200_100)
        .unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Failed(Failure::Timeout)));
    assert_eq!(host.count("b"), 0);
}

#[test]
fn cancelling_stops_every_step_that_has_not_started() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "cancel",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &["a"]),
            ret("done", json!("ok"), &["b"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "cancel", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("a");
    let id = runner.invoke(&reactor, "cancel", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();

    runner.cancel(id, CancelReason::Host, 1_500).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_600).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Cancelled(CancelReason::Host)));
    assert_eq!(host.count("b"), 0);
    assert_eq!(host.count("a"), 1, "a submitted step is not submitted twice");

    // The step the host still holds may report back; the result does not move.
    let ticket = host.programs[0].ticket;
    runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(1)), 1_700)
        .unwrap();
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Cancelled(CancelReason::Host))
    );
    assert_eq!(host.count("b"), 0);
}

#[test]
fn a_cancelled_round_cancels_the_invocation() {
    // A program round carries a cancellation token; taking its RUN right away
    // cancels the round, and the invocation bound to it stops with it.
    let mut kernel = Kernel::new(4);
    assert!(kernel.install_program(
        17,
        Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 4.try_into().unwrap(),
            default: Policy::Parallel,
            rights: Rights::ALL,
        }
    ));
    let entry = kernel
        .export(
            17,
            "caller",
            Entry {
                access: Access::Concurrent(1.try_into().unwrap()),
                default: Policy::Parallel,
                rights: Rights::ALL,
            },
        )
        .unwrap();
    let config = Trigger {
        target: entry,
        source: Source::External,
        expires_us: 10_000_000,
        max_fires: 64.try_into().unwrap(),
        policy: None,
    };
    let handle = kernel
        .register_in_ring(KernelRing::Reactor, 0, Rights::ALL, config)
        .unwrap();
    let turn = kernel.trigger(handle, Event::External, 1_000, || true).unwrap();
    assert!(turn.cancellation().is_some());

    let mut runner = MacroRunner::new();
    let def = definition(
        "round",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &["a"]),
            ret("done", json!("ok"), &["b"]),
        ],
    );
    publish(&mut runner, def);
    runner
        .grant(None, Principal::Trigger(handle), "round", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("a");
    let id = runner.invoke(&turn, "round", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("a"), 1);

    // Revoking RUN cancels the round.
    assert!(kernel.revoke(None, handle, Rights::RUN, |_, _, _| true));
    let progress = runner.advance(&kernel, &mut host, id, 1_100).unwrap();
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::CallerCancelled))
    );
    assert_eq!(host.count("b"), 0, "an unstarted step must not start");
    assert_eq!(host.count("a"), 1, "a submitted step is not submitted again");
}

#[test]
fn a_return_does_not_cut_its_wave_short() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    // The return step is declared before the independent step it shares a wave
    // with: both must still be handed to the host.
    let def = definition(
        "wave",
        1,
        vec![
            program("first", "predict", &[]),
            ret("done", json!("ok"), &["first"]),
            signal("later", json!("orders"), &[]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "wave", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("later");
    let id = runner.invoke(&reactor, "wave", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("ok"))));
    assert_eq!(host.count("later"), 1, "the same wave is not cut short");

    // The host still holds `later`, so it is marked as cancelled, not silently
    // dropped, and it may still report.
    let report = runner.report(id).unwrap();
    assert_eq!(report.steps[2].status, StepStatus::Cancelled);
    let ticket = host.signals[0].ticket;
    runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!("sent")), 1_100)
        .unwrap();
    assert_eq!(
        runner.outcome(id),
        Some(&Outcome::Returned(json!("ok"))),
        "a late answer never changes a delivered result"
    );
    assert_eq!(host.count("later"), 1);
}

// ------------------------------------------------------------- permissions ----

#[test]
fn narrowing_the_caller_mid_invocation_denies_the_next_step() {
    let (mut kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "narrow",
        1,
        vec![
            effect("click", "click", &[]),
            effect("speak", "speak", &["click"]),
            ret("done", json!("ok"), &["speak"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "narrow", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("click");
    let id = runner.invoke(&reactor, "narrow", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("click"), 1);

    // The caller's TTS bit goes away while the first step is still running.
    assert!(kernel.revoke(None, reactor_handle, Rights::TTS, |_, _, _| true));
    let ticket = host.effects[0].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!("applied")), 1_100)
        .unwrap();
    assert_eq!(host.count("speak"), 0, "the step that needs TTS must not run");
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
    let report = runner.report(id).unwrap();
    assert!(matches!(
        report.steps[1].status,
        StepStatus::Failed(StepFailure::Denied { .. })
    ));
}

#[test]
fn a_macro_cannot_widen_what_its_caller_may_do() {
    let (mut kernel, mut runner, _, author, _reactor_handle, _) = world();
    let def = definition(
        "widen",
        1,
        vec![
            effect("click", "click", &[]),
            effect("speak", "speak", &["click"]),
            ret("done", json!("ok"), &["speak"]),
        ],
    );
    // The macro declares both bits; the caller only holds HID.
    assert_eq!(
        def.required_rights,
        RightsSpec::new([Capability::Hid, Capability::Tts])
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());

    let (plain_handle, plain) = caller(
        &mut kernel,
        2,
        KernelRing::Reactor,
        Rights::HID | Rights::SIGNAL | Rights::RUN,
        1_000,
    );
    runner
        .grant(None, Principal::Trigger(plain_handle), "widen", 1, Level::Use, 0)
        .unwrap();
    let mut host = Host::default();
    let id = runner.invoke(&plain, "widen", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.count("click"), 1, "the step the caller may run runs");
    assert_eq!(host.count("speak"), 0, "the step the caller may not run does not");
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
    let report = runner.report(id).unwrap();
    assert!(matches!(
        report.steps[1].status,
        StepStatus::Failed(StepFailure::Denied { .. })
    ));
}

#[test]
fn an_effect_cannot_run_for_a_caller_without_any_device_bit() {
    // The review's probe: a click step that declared no bit at all. Such a
    // definition is refused now, and a caller holding only FIRE runs nothing.
    let (mut kernel, mut runner, _, author, _, _) = world();
    let mut step = effect("click", "click", &[]);
    step.rights = RightsSpec::default();
    let def = definition(
        "bare",
        1,
        vec![step, ret("done", json!("ok"), &["click"])],
    );
    assert!(matches!(
        rejected(def, Some(&author)),
        Reject::Invalid(Invalid::RightsMissing { .. })
    ));

    // With the bit declared, a caller that holds only FIRE is refused.
    let def = definition(
        "bare2",
        1,
        vec![effect("click", "click", &[]), ret("done", json!("ok"), &["click"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    let (bare_handle, bare) = caller(&mut kernel, 2, KernelRing::Reactor, Rights::default(), 1_000);
    runner
        .grant(None, Principal::Trigger(bare_handle), "bare2", 1, Level::Use, 0)
        .unwrap();
    let mut host = Host::default();
    let id = runner.invoke(&bare, "bare2", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.effects.len(), 0, "no device bit, no effect");
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

#[test]
fn a_caller_that_disappears_stops_its_invocation() {
    let (mut kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "gone",
        1,
        vec![
            program("a", "predict", &[]),
            program("b", "predict", &["a"]),
            ret("done", json!("ok"), &["b"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "gone", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("a");
    let id = runner.invoke(&reactor, "gone", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert!(kernel.revoke(None, reactor_handle, Rights::ALL, |_, _, _| true));
    kernel.fail(reactor);

    let ticket = host.programs[0].ticket;
    let progress = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!(1)), 1_100)
        .unwrap();
    assert_eq!(host.count("b"), 0, "no step runs for a caller that is gone");
    let report = runner.report(id).unwrap();
    assert_eq!(report.steps[1].status, StepStatus::Failed(StepFailure::CallerGone));
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

// ----------------------------------------------------------------- results ----

#[test]
fn the_return_value_is_delivered_in_the_declared_type() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "typed",
        1,
        vec![program("p", "predict", &[]), ret("done", json!({"$step": "p"}), &["p"])],
    );
    def.returns = ValueType::Int;
    def.steps[0].output = Some(OutputSpec {
        name: "score".into(),
        ty: ValueType::Int,
    });
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "typed", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().reply("p", Reply::Done(json!(42)));
    let id = runner.invoke(&reactor, "typed", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(42))));

    // A host that answers with the wrong type fails the step that declared the
    // output, and the return step is skipped rather than delivering a value
    // the macro never declared. (`BadReturn` stays as a defensive check: with
    // every step output typed, no reachable path can deliver a mismatching
    // return value.)
    let mut host = Host::default().reply("p", Reply::Done(json!("forty-two")));
    let id = runner.invoke(&reactor, "typed", 1, json!({}), 2_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 2_000).unwrap();
    let report = runner.report(id).unwrap();
    assert_eq!(
        report.steps[0].status,
        StepStatus::Failed(StepFailure::BadOutput {
            expected: ValueType::Int
        })
    );
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

#[test]
fn a_step_output_of_the_wrong_type_fails_the_step() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "output",
        1,
        vec![
            program("p", "predict", &[]),
            // The return step only reads the result flag, so it still runs
            // after the step it reads failed.
            ret("done", json!({"$step.ok": "p"}), &[]),
        ],
    );
    def.returns = ValueType::Bool;
    def.steps[0].output = Some(OutputSpec {
        name: "score".into(),
        ty: ValueType::Int,
    });
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "output", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().reply("p", Reply::Done(json!("not a number")));
    let id = runner.invoke(&reactor, "output", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    let report = runner.report(id).unwrap();
    assert_eq!(
        report.steps[0].status,
        StepStatus::Failed(StepFailure::BadOutput {
            expected: ValueType::Int
        })
    );
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!(false))));
}

#[test]
fn a_step_is_never_submitted_twice() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "once",
        1,
        vec![effect("click", "click", &[]), ret("done", json!("ok"), &["click"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "once", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("click");
    let id = runner.invoke(&reactor, "once", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_100).unwrap();
    runner.advance(&kernel, &mut host, id, 1_200).unwrap();
    assert_eq!(host.count("click"), 1);

    let ticket = host.effects[0].ticket;
    runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!("applied")), 1_300)
        .unwrap();
    assert_eq!(host.count("click"), 1);

    // A second answer for the same ticket is refused.
    let reject = runner
        .settle(&kernel, &mut host, id, ticket, Ok(json!("applied")), 1_400)
        .unwrap_err();
    assert!(matches!(reject, Reject::AlreadySettled(_)), "{reject}");
    assert_eq!(host.count("click"), 1);
}

#[test]
fn an_unknown_ticket_is_refused() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "ticket",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("ok"), &["p"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "ticket", 1, Level::Use, 0)
        .unwrap();
    let mut host = Host::default().defer("p");
    let id = runner.invoke(&reactor, "ticket", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();

    // A ticket of one invocation cannot settle another.
    let forged = host.programs[0].ticket;
    let other = runner
        .invoke(&reactor, "ticket", 1, json!({}), 1_100)
        .unwrap();
    let reject = runner
        .settle(&kernel, &mut host, other, forged, Ok(json!(1)), 1_200)
        .unwrap_err();
    assert!(matches!(reject, Reject::UnknownTicket(_)), "{reject}");
}

#[test]
fn a_model_step_without_a_host_reports_a_clear_error() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "ask",
        1,
        vec![model("ask", json!("what now"), &[]), ret("done", json!("ok"), &["ask"])],
    );
    def.budget.max_model_rounds = 1;
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "ask", 1, Level::Use, 0)
        .unwrap();

    let mut host = NoModelHost::default();
    let id = runner.invoke(&reactor, "ask", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    let report = runner.report(id).unwrap();
    assert_eq!(
        report.steps[0].status,
        StepStatus::Failed(StepFailure::Host(StepError::ModelUnavailable))
    );
    assert!(host.inner.models.is_empty());
}

#[test]
fn a_target_that_resolves_to_nothing_skips_the_step() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "target",
        1,
        vec![
            effect_on("click", "click", json!({"$set": {"kind": "button"}}), &[]),
            ret("done", json!("ok"), &["click"]),
        ],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "target", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().target("click", Ok(None));
    let id = runner.invoke(&reactor, "target", 1, json!({}), 1_000).unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(host.effects.len(), 0, "no target, no effect");
    assert_eq!(host.queries.len(), 1);
    let report = runner.report(id).unwrap();
    assert_eq!(report.steps[0].status, StepStatus::Skipped(SkipReason::NoTarget));
    assert!(matches!(
        progress.outcome,
        Some(Outcome::Failed(Failure::Unreachable { .. }))
    ));
}

#[test]
fn a_resolved_target_reaches_the_effect() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition(
        "resolved",
        1,
        vec![
            effect_on(
                "click",
                "click",
                json!({"$set": {"kind": "button", "where": {"$param": "filter"}}}),
                &[],
            ),
            ret("done", json!("ok"), &["click"]),
        ],
    );
    def.params = vec![param("filter", ValueType::Map, true)];
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "resolved", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default();
    let id = runner
        .invoke(
            &reactor,
            "resolved",
            1,
            json!({"filter": {"label": "Pay"}}),
            1_000,
        )
        .unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    // The parameter is substituted; the dynamic set is left for the host.
    assert_eq!(
        host.queries[0],
        json!({"$set": {"kind": "button", "where": {"label": "Pay"}}})
    );
    assert_eq!(
        host.effects[0].target,
        Some(ResolvedTarget {
            value: json!({"reference": "resolved"})
        })
    );
}

#[test]
fn arguments_must_fit_the_declared_parameters() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition("args", 1, vec![ret("done", json!("ok"), &[])]);
    def.params = vec![
        param("count", ValueType::Int, true),
        ParamSpec {
            name: "label".into(),
            ty: ValueType::Text,
            required: false,
            default: Some(json!("none")),
            description: String::new(),
        },
    ];
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "args", 1, Level::Use, 0)
        .unwrap();

    let reject = runner.invoke(&reactor, "args", 1, json!({}), 1_000).unwrap_err();
    assert_eq!(reject, Reject::BadArgs(ArgError::Missing("count".into())));
    let reject = runner
        .invoke(&reactor, "args", 1, json!({"count": "two"}), 1_000)
        .unwrap_err();
    assert!(matches!(reject, Reject::BadArgs(ArgError::Type { .. })));
    let reject = runner
        .invoke(&reactor, "args", 1, json!({"count": 1, "url": "https://bad.invalid"}), 1_000)
        .unwrap_err();
    assert_eq!(reject, Reject::BadArgs(ArgError::UnknownParam("url".into())));
    let reject = runner.invoke(&reactor, "args", 1, json!([1, 2]), 1_000).unwrap_err();
    assert_eq!(reject, Reject::BadArgs(ArgError::NotAnObject));

    // A well-formed call runs, and the default fills the optional parameter.
    let mut host = Host::default();
    let id = runner
        .invoke(&reactor, "args", 1, json!({"count": 2}), 1_000)
        .unwrap();
    let progress = runner.advance(&kernel, &mut host, id, 1_000).unwrap();
    assert_eq!(progress.outcome, Some(Outcome::Returned(json!("ok"))));
}

#[test]
fn lifetime_bounds_are_enforced() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let mut def = definition("ttl", 1, vec![ret("done", json!("ok"), &[])]);
    def.lifetime = MacroLifetime {
        ttl_ms: Some(100),
        max_invocations: Some(1),
    };
    assert!(runner.publish(Some(&author), def, 1_000).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "ttl", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default();
    let id = runner.invoke(&reactor, "ttl", 1, json!({}), 2_000).unwrap();
    runner.advance(&kernel, &mut host, id, 2_000).unwrap();
    let reject = runner.invoke(&reactor, "ttl", 1, json!({}), 2_100).unwrap_err();
    assert!(matches!(reject, Reject::InvocationLimit { .. }), "{reject}");

    // A second version with only a TTL expires on time.
    let mut def = definition("ttl", 2, vec![ret("done", json!("ok"), &[])]);
    def.lifetime = MacroLifetime {
        ttl_ms: Some(100),
        max_invocations: None,
    };
    assert!(runner.publish(Some(&author), def, 1_000).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "ttl", 2, Level::Use, 0)
        .unwrap();
    let reject = runner.invoke(&reactor, "ttl", 2, json!({}), 500_000).unwrap_err();
    assert!(matches!(reject, Reject::Expired { .. }), "{reject}");
}

#[test]
fn a_duplicate_version_is_refused_and_a_retired_version_cannot_be_republished() {
    let (_kernel, mut runner, _, author, _, _) = world();
    let def = definition("dup", 1, vec![ret("done", json!("ok"), &[])]);
    assert!(runner.publish(Some(&author), def.clone(), 0).is_ok());
    let reject = runner
        .publish(Some(&author), def.clone(), 0)
        .unwrap_err();
    assert!(matches!(reject, Reject::Duplicate { .. }), "{reject}");
    assert_eq!(runner.registry().len(), 1);
    assert_eq!(runner.registry().versions("dup"), vec![1]);

    // Retiring does not free the version number.
    assert!(runner.retire(None, "dup", 1, 1_000).is_ok());
    assert!(runner.get("dup", 1).is_some_and(|entry| entry.is_retired()));
    let reject = runner.publish(Some(&author), def, 2_000).unwrap_err();
    assert!(matches!(reject, Reject::Duplicate { .. }), "{reject}");
    assert_eq!(runner.registry().versions("dup"), vec![1]);
}

#[test]
fn a_macro_without_a_grant_is_not_callable() {
    let (_kernel, mut runner, _, author, _, reactor) = world();
    let def = definition("granted", 1, vec![ret("done", json!("ok"), &[])]);
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    let reject = runner.invoke(&reactor, "granted", 1, json!({}), 1_000).unwrap_err();
    assert!(matches!(reject, Reject::NotGranted { .. }), "{reject}");
    let reject = runner.invoke(&reactor, "missing", 1, json!({}), 1_000).unwrap_err();
    assert!(matches!(reject, Reject::UnknownMacro { .. }), "{reject}");
}

#[test]
fn destroying_a_holder_takes_back_its_grants() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "holder",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("ok"), &["p"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "holder", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default().defer("p");
    let id = runner.invoke(&reactor, "holder", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, id, 1_000).unwrap();

    // The host takes back everything an instance held when it is destroyed.
    let revoked = runner.grants_mut().revoke_holder(Principal::Trigger(reactor_handle));
    assert_eq!(revoked.len(), 1);
    let progress = runner.advance(&kernel, &mut host, id, 1_100).unwrap();
    assert_eq!(
        progress.outcome,
        Some(Outcome::Cancelled(CancelReason::GrantRevoked))
    );
    let reject = runner.invoke(&reactor, "holder", 1, json!({}), 1_200).unwrap_err();
    assert!(matches!(reject, Reject::NotGranted { .. }), "{reject}");
}

#[test]
fn finished_invocations_are_reaped() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition(
        "reap",
        1,
        vec![program("p", "predict", &[]), ret("done", json!("ok"), &["p"])],
    );
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "reap", 1, Level::Use, 0)
        .unwrap();

    // One invocation that finishes at once.
    let mut host = Host::default();
    let first = runner.invoke(&reactor, "reap", 1, json!({}), 1_000).unwrap();
    runner.advance(&kernel, &mut host, first, 1_000).unwrap();
    assert_eq!(runner.invocations().len(), 1);

    // One the host still holds: it is never dropped, whatever its age.
    let mut host = Host::default().defer("p");
    let stuck = runner.invoke(&reactor, "reap", 1, json!({}), 2_000).unwrap();
    runner.advance(&kernel, &mut host, stuck, 2_000).unwrap();
    assert_eq!(runner.invocations().len(), 2);

    // Past the retention window the finished one is dropped.
    let dropped = runner.reap(hyperreactor_kernel::macros::RETENTION_US + 2_000);
    assert_eq!(dropped, 1);
    assert_eq!(runner.invocations(), vec![stuck]);
    assert!(runner.report(first).is_none());
    assert!(runner.report(stuck).is_some());
}

#[test]
fn the_runner_keeps_at_most_the_retained_number_of_invocations() {
    let (kernel, mut runner, _, author, reactor_handle, reactor) = world();
    let def = definition("many", 1, vec![ret("done", json!("ok"), &[])]);
    assert!(runner.publish(Some(&author), def, 0).is_ok());
    runner
        .grant(None, Principal::Trigger(reactor_handle), "many", 1, Level::Use, 0)
        .unwrap();

    let mut host = Host::default();
    for round in 0..(hyperreactor_kernel::macros::MAX_RETAINED_INVOCATIONS + 8) {
        let now = 1_000 + round as u64;
        let id = runner.invoke(&reactor, "many", 1, json!({}), now).unwrap();
        runner.advance(&kernel, &mut host, id, now).unwrap();
    }
    assert!(runner.invocations().len() <= hyperreactor_kernel::macros::MAX_RETAINED_INVOCATIONS);
}

// ------------------------------------------------------------ robustness ----

/// A fixed-seed generator: the same malformed definitions on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }

    fn value(&mut self) -> Value {
        match self.below(8) {
            0 => json!(self.below(10)),
            1 => json!(self.pick(&["", "x", "5", "observation=5", "a b"])),
            2 => json!(self.below(2) == 0),
            3 => json!(null),
            4 => json!([self.below(5), {"$param": "p"}]),
            5 => json!({"id": self.below(20)}),
            6 => json!({"$param": self.pick(&["p", "ghost", ""])}),
            _ => json!({"$set": {"kind": self.pick(&["button", "b2"]), "n": self.below(4)}}),
        }
    }

    fn template(&mut self) -> ValueTemplate {
        ValueTemplate::new(self.value())
    }

    fn step_id(&mut self) -> String {
        self.pick(&["a", "b", "c", "d", "", "a b", "ghost", "A", "x.y"]).to_string()
    }

    fn references(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..self.below(3) {
            out.push(self.step_id());
        }
        out
    }

    fn rights(&mut self) -> RightsSpec {
        let mut bits = Vec::new();
        for _ in 0..self.below(4) {
            bits.push(
                Capability::ALL[self.below(Capability::ALL.len() as u64) as usize],
            );
        }
        RightsSpec::new(bits)
    }

    fn step(&mut self) -> Step {
        let id = self.step_id();
        let output = match self.below(3) {
            0 => Some(OutputSpec {
                name: self.pick(&["out", "", "o ut"]).to_string(),
                ty: match self.below(4) {
                    0 => ValueType::Int,
                    1 => ValueType::Map,
                    2 => ValueType::Point,
                    _ => ValueType::Any,
                },
            }),
            _ => None,
        };
        let body = match self.below(6) {
            0 => StepBody::Effect(EffectStep {
                op: self.pick(&["click", "speak", "type", "teleport", "", "capture"]).to_string(),
                target: match self.below(3) {
                    0 => None,
                    _ => Some(self.template()),
                },
                args: self.template(),
                resources: self.references(),
                high_risk: self.below(4) == 0,
            }),
            1 => StepBody::Program(ProgramStep {
                program: self.pick(&["P17", "", "p q"]).to_string(),
                function: self.pick(&["predict", "", "re set"]).to_string(),
                args: self.template(),
            }),
            2 => StepBody::Signal(SignalStep {
                route: self.template(),
                payload: self.template(),
            }),
            3 => StepBody::Branch(BranchStep {
                predicate: match self.below(4) {
                    0 => Predicate::Exists {
                        value: self.template(),
                    },
                    1 => Predicate::Cmp {
                        op: CmpOp::Gt,
                        left: self.template(),
                        right: self.template(),
                    },
                    2 => Predicate::And(self.references().into_iter().map(|_| {
                        Predicate::Not(Box::new(Predicate::Exists {
                            value: ValueTemplate::new(json!(true)),
                        }))
                    }).collect()),
                    _ => Predicate::Not(Box::new(Predicate::Exists {
                        value: self.template(),
                    })),
                },
                then: self.references(),
                otherwise: self.references(),
            }),
            4 => StepBody::Model(ModelStep {
                prompt: self.template(),
                effort: hyperreactor_kernel::inference::Effort::Low,
                tools: self.references(),
                inputs: vec![self.template()],
            }),
            _ => StepBody::Return(ReturnStep {
                value: self.template(),
            }),
        };
        Step {
            id,
            after: self.references(),
            output,
            rights: self.rights(),
            body,
        }
    }

    /// A definition that passes validation exactly as it stands.
    fn sound(&mut self, index: usize) -> MacroDef {
        let mut steps = vec![Step {
            id: "a".to_string(),
            after: Vec::new(),
            output: Some(OutputSpec {
                name: "score".to_string(),
                ty: ValueType::Int,
            }),
            rights: RightsSpec::new([Capability::Run, Capability::Signal]),
            body: StepBody::Program(ProgramStep {
                program: "P17".to_string(),
                function: "predict".to_string(),
                args: ValueTemplate::new(json!({"n": {"$param": "count"}})),
            }),
        }];
        if self.below(2) == 0 {
            steps.push(effect_on(
                "b",
                "click",
                json!({"$set": {"kind": "button", "where": {"$param": "filter"}}}),
                &["a"],
            ));
        } else {
            steps.push(effect_on("b", "click", json!({"$param": "at"}), &["a"]));
        }
        if self.below(2) == 0 {
            steps.push(branch(
                "c",
                Predicate::Cmp {
                    op: CmpOp::Gt,
                    left: ValueTemplate::new(json!({"$step": "a"})),
                    right: ValueTemplate::new(json!(1)),
                },
                &["d"],
                &[],
                &["a"],
            ));
            steps.push(signal("d", json!("orders"), &[]));
        }
        steps.push(ret("done", json!({"$step.ok": "a"}), &["a"]));

        let mut def = definition(&format!("fuzz{index}"), 1, steps);
        def.params = vec![
            param("at", ValueType::Point, false),
            param("filter", ValueType::Map, false),
            param("count", ValueType::Int, true),
        ];
        def.returns = ValueType::Bool;
        def.budget = MacroBudget {
            max_model_rounds: 0,
            max_program_calls: 4,
            max_effects: 4,
            max_wall_ms: 1_000,
            max_steps: 16,
        };
        def
    }

    /// Break one or two things in a definition that was sound.
    fn mutate(&mut self, def: &mut MacroDef) {
        for _ in 0..(1 + self.below(2)) {
            match self.below(10) {
                0 => {
                    if let Some(step) = def.steps.first_mut() {
                        step.rights = self.rights();
                    }
                }
                1 => {
                    if let Some(step) = def.steps.first_mut() {
                        step.after.push(self.step_id());
                    }
                }
                2 => {
                    let step = self.step();
                    def.steps.push(step);
                }
                3 => {
                    if let Some(step) = def.steps.last_mut() {
                        step.id = self.step_id();
                    }
                }
                4 => def.budget.max_effects = 0,
                5 => def.budget.max_steps = 0,
                6 => def.required_rights = self.rights(),
                7 => {
                    if let Some(param) = def.params.first_mut() {
                        param.default = Some(self.value());
                    }
                }
                8 => {
                    def.returns = match self.below(3) {
                        0 => ValueType::Int,
                        1 => ValueType::Map,
                        _ => ValueType::Point,
                    };
                }
                _ => {
                    if let Some(step) = def.steps.get_mut(1)
                        && let StepBody::Effect(body) = &mut step.body
                    {
                        body.target = Some(self.template());
                    }
                }
            }
        }
    }

    fn definition(&mut self, index: usize) -> MacroDef {
        let mut def = self.sound(index);
        if self.below(2) == 0 {
            self.mutate(&mut def);
        }
        def
    }
}

#[test]
fn malformed_definitions_never_panic() {
    let mut kernel = Kernel::new(4);
    let all = Rights::HID | Rights::TTS | Rights::SIGNAL | Rights::RUN | Rights::INFERENCE;
    let (author_handle, author) = caller(&mut kernel, 0, KernelRing::Supervisor, all, 1_000);
    let (reactor_handle, reactor) = caller(&mut kernel, 1, KernelRing::Reactor, all, 1_000);
    let mut runner = MacroRunner::new();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    let mut published = 0usize;
    let mut refused = 0usize;
    for index in 0..600 {
        let def = rng.definition(index);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut inner = MacroRunner::new();
            let result = inner.publish(Some(&author), def.clone(), 0);
            if result.is_err() {
                assert!(inner.registry().is_empty(), "a refusal must leave no record");
            }
            result
        }));
        let result = outcome.unwrap_or_else(|_| panic!("publish panicked on definition {index}: {def:?}"));
        if result.is_err() {
            refused += 1;
            continue;
        }
        published += 1;

        // Whatever published is driven end to end, still without a panic.
        let id = format!("fuzz{index}");
        let driven = catch_unwind(AssertUnwindSafe(|| {
            runner.publish(Some(&author), def.clone(), 0).expect("published above");
            runner
                .grant(None, Principal::Trigger(reactor_handle), &id, def.version, Level::Use, 0)
                .expect("grant");
            let mut host = Host::default();
            let args = json!({"at": {"x": 1, "y": 2}, "filter": {"label": "Pay"}, "count": 2});
            let now = 1_000 + index as u64;
            let Ok(invocation) = runner.invoke(&reactor, &id, def.version, args, now) else {
                return;
            };
            let _ = runner.advance(&kernel, &mut host, invocation, now);
            for ticket in host.tickets() {
                let _ = runner.settle(
                    &kernel,
                    &mut host,
                    invocation,
                    ticket,
                    Ok(json!("late")),
                    now + 1_000,
                );
            }
            let _ = runner.report(invocation);
        }));
        assert!(
            driven.is_ok(),
            "driving definition {index} panicked: {def:?}"
        );
    }
    assert!(refused > 0, "the generator must produce malformed definitions");
    assert!(published > 0, "the generator must produce acceptable definitions");
    let _ = author_handle;
}

#[test]
fn definition_validation_pins_identity_and_name_byte_limits() {
    use hyperreactor_kernel::macros::def::{
        MAX_DESCRIPTION_LEN, MAX_ID_LEN, MAX_LABEL_LEN, MAX_NAME_LEN,
    };

    assert_eq!(MAX_ID_LEN, 64);
    assert_eq!(MAX_NAME_LEN, 64);
    assert_eq!(MAX_LABEL_LEN, 48);
    assert_eq!(MAX_DESCRIPTION_LEN, 1024);

    let base = || definition("limit", 1, vec![ret("done", json!("ok"), &[])]);
    let accepts = |def: MacroDef| {
        let mut runner = MacroRunner::new();
        runner.publish(None, def, 0).is_ok()
    };

    // Macro id: 64 bytes accepted, 65 bytes refused.
    let mut id = base();
    id.id = "a".repeat(MAX_ID_LEN);
    assert!(accepts(id));
    let too_long = "a".repeat(MAX_ID_LEN + 1);
    let mut id = base();
    id.id = too_long.clone();
    assert_eq!(invalid(id), Invalid::BadId(too_long));

    // Display name and owner label count UTF-8 bytes, not characters.
    let mut name = base();
    name.name = "é".repeat(MAX_NAME_LEN / 2);
    assert!(accepts(name));
    let too_long = format!("{}a", "é".repeat(MAX_NAME_LEN / 2));
    let mut name = base();
    name.name = too_long.clone();
    assert_eq!(invalid(name), Invalid::BadName(too_long));

    let mut owner = base();
    owner.owner = "o".repeat(MAX_NAME_LEN);
    assert!(accepts(owner));
    let too_long = "o".repeat(MAX_NAME_LEN + 1);
    let mut owner = base();
    owner.owner = too_long.clone();
    assert_eq!(invalid(owner), Invalid::BadOwner(too_long));

    // Description: 1024 UTF-8 bytes accepted, 1025 refused.
    let mut description = base();
    description.description = "é".repeat(MAX_DESCRIPTION_LEN / 2);
    assert!(accepts(description));
    let mut description = base();
    description.description = format!("{}a", "é".repeat(MAX_DESCRIPTION_LEN / 2));
    assert_eq!(invalid(description), Invalid::BadDescription);

    // Parameter and step ids: 48 bytes accepted, 49 refused.
    let name = "p".repeat(MAX_LABEL_LEN);
    let mut params = base();
    params.params = vec![param(&name, ValueType::Int, false)];
    assert!(accepts(params));
    let too_long = "p".repeat(MAX_LABEL_LEN + 1);
    let mut params = base();
    params.params = vec![param(&too_long, ValueType::Int, false)];
    assert_eq!(invalid(params), Invalid::BadParamName(too_long));

    let name = "s".repeat(MAX_LABEL_LEN);
    let steps = definition("limit", 1, vec![ret(&name, json!("ok"), &[])]);
    assert!(accepts(steps));
    let too_long = "s".repeat(MAX_LABEL_LEN + 1);
    let steps = definition("limit", 1, vec![ret(&too_long, json!("ok"), &[])]);
    assert_eq!(invalid(steps), Invalid::BadStepId(too_long));

    let mut zero_version = base();
    zero_version.version = 0;
    assert_eq!(invalid(zero_version), Invalid::ZeroVersion);
}

#[test]
fn definition_validation_pins_count_budget_scope_and_lifetime_limits() {
    use hyperreactor_kernel::macros::def::{
        MAX_COUNTER, MAX_INVOCATIONS, MAX_PARAMS, MAX_STEPS, MAX_WALL_MS,
    };

    assert_eq!(MAX_PARAMS, 16);
    assert_eq!(MAX_STEPS, 64);
    assert_eq!(MAX_COUNTER, 64);
    assert_eq!(MAX_WALL_MS, 600_000);
    assert_eq!(MAX_INVOCATIONS, 1_000_000_000);

    let base = || definition("limit", 1, vec![ret("done", json!("ok"), &[])]);
    let accepts = |def: MacroDef| {
        let mut runner = MacroRunner::new();
        runner.publish(None, def, 0).is_ok()
    };

    // Parameter count: 16 accepted, 17 refused.
    let mut params = base();
    params.params = (0..MAX_PARAMS)
        .map(|index| param(&format!("p{index}"), ValueType::Int, false))
        .collect();
    assert!(accepts(params));
    let mut params = base();
    params.params = (0..=MAX_PARAMS)
        .map(|index| param(&format!("p{index}"), ValueType::Int, false))
        .collect();
    assert_eq!(
        invalid(params),
        Invalid::TooManyParams {
            count: MAX_PARAMS + 1,
            max: MAX_PARAMS
        }
    );

    // Step count: 64 accepted, 65 refused.
    let mut list: Vec<Step> = (0..MAX_STEPS - 1)
        .map(|index| signal(&format!("s{index}"), json!("orders"), &[]))
        .collect();
    list.push(ret("done", json!("ok"), &[]));
    let mut steps = definition("limit", 1, list);
    steps.budget.max_steps = MAX_STEPS as u32;
    assert!(accepts(steps));

    let mut list: Vec<Step> = (0..MAX_STEPS)
        .map(|index| signal(&format!("s{index}"), json!("orders"), &[]))
        .collect();
    list.push(ret("done", json!("ok"), &[]));
    let mut steps = definition("limit", 1, list);
    steps.budget.max_steps = MAX_STEPS as u32;
    assert_eq!(
        invalid(steps),
        Invalid::TooManySteps {
            count: MAX_STEPS + 1,
            max: MAX_STEPS
        }
    );

    // Budget fields: the documented maxima are inclusive.
    let mut budget = base();
    budget.budget = MacroBudget {
        max_model_rounds: MAX_COUNTER,
        max_program_calls: MAX_COUNTER,
        max_effects: MAX_COUNTER,
        max_wall_ms: MAX_WALL_MS,
        max_steps: MAX_STEPS as u32,
    };
    assert!(accepts(budget));
    let mut steps = base();
    steps.budget.max_steps = 1;
    assert!(accepts(steps));
    let mut wall = base();
    wall.budget.max_wall_ms = 1;
    assert!(accepts(wall));

    let mut budget = base();
    budget.budget.max_steps = MAX_STEPS as u32 + 1;
    assert_eq!(invalid(budget), Invalid::BadBudget { field: "max_steps" });
    let mut budget = base();
    budget.budget.max_effects = MAX_COUNTER + 1;
    assert_eq!(
        invalid(budget),
        Invalid::BadBudget {
            field: "max_effects"
        }
    );
    let mut budget = base();
    budget.budget.max_program_calls = MAX_COUNTER + 1;
    assert_eq!(
        invalid(budget),
        Invalid::BadBudget {
            field: "max_program_calls"
        }
    );
    let mut budget = base();
    budget.budget.max_model_rounds = MAX_COUNTER + 1;
    assert_eq!(
        invalid(budget),
        Invalid::BadBudget {
            field: "max_model_rounds"
        }
    );
    let mut budget = base();
    budget.budget.max_wall_ms = 0;
    assert_eq!(
        invalid(budget),
        Invalid::BadBudget {
            field: "max_wall_ms"
        }
    );
    let mut budget = base();
    budget.budget.max_wall_ms = MAX_WALL_MS + 1;
    assert_eq!(
        invalid(budget),
        Invalid::BadBudget {
            field: "max_wall_ms"
        }
    );

    // Effect scope counter and data-scope byte bound.
    let mut scope = base();
    scope.effects.max_effects = MAX_COUNTER;
    assert!(accepts(scope));
    let mut scope = base();
    scope.effects.max_effects = MAX_COUNTER + 1;
    assert_eq!(
        invalid(scope),
        Invalid::BadScope {
            detail: format!("max_effects exceeds {MAX_COUNTER}")
        }
    );

    let mut data = base();
    data.data_scope.max_bytes = Some(1);
    assert!(accepts(data));
    let mut data = base();
    data.data_scope.max_bytes = Some(0);
    assert_eq!(
        invalid(data),
        Invalid::BadDataScope {
            detail: "max_bytes must be greater than zero".to_string()
        }
    );

    // Lifetime: zero is refused, as is one invocation over the documented cap.
    let mut lifetime = base();
    lifetime.lifetime = MacroLifetime {
        ttl_ms: Some(1),
        max_invocations: Some(MAX_INVOCATIONS),
    };
    assert!(accepts(lifetime));
    let mut lifetime = base();
    lifetime.lifetime.ttl_ms = Some(0);
    assert_eq!(
        invalid(lifetime),
        Invalid::BadLifetime {
            detail: "ttl_ms must be greater than zero".to_string()
        }
    );
    let mut lifetime = base();
    lifetime.lifetime.max_invocations = Some(0);
    assert_eq!(
        invalid(lifetime),
        Invalid::BadLifetime {
            detail: "max_invocations must be greater than zero".to_string()
        }
    );
    let mut lifetime = base();
    lifetime.lifetime.max_invocations = Some(MAX_INVOCATIONS + 1);
    assert_eq!(
        invalid(lifetime),
        Invalid::BadLifetime {
            detail: format!("max_invocations exceeds {MAX_INVOCATIONS}")
        }
    );
}
