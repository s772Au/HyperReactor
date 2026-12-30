//! Regression guards for the standalone macro step executor's hot paths.
//!
//! A pending effect is polled on every host tick. Polling must not clone the
//! invocation report just to re-read the start time it already recorded, and
//! looking a bound program function up by name must not allocate fresh key
//! strings. Both paths are measured with a counting allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::contract::perm::Level;
use hyperreactor_kernel::inference::Effort;
use hyperreactor_kernel::macros::step_host::{
    Directory, EffectOutcome, EffectSink, KernelCell, ModelBudget, ModelOutcome, ModelStep,
    StepExecutor, TargetResolver,
};
use hyperreactor_kernel::macros::{
    Capability, DataScope, EffectScope, EffectStep, MacroBudget, MacroDef, MacroLifetime,
    MacroRunner, Principal, ResolvedTarget, ReturnStep, RightsSpec, Step, StepBody, StepError,
    Token, ValueTemplate, ValueType,
};
use hyperreactor_kernel::triggers::{Event, Source, Target, Trigger};
use hyperreactor_kernel::{Kernel, Ring as KernelRing, Rights, Turn};
use serde_json::{json, Value};

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.load(Ordering::Relaxed)
}

struct PendingSink;

impl EffectSink for PendingSink {
    type Ticket = u64;

    fn submit(
        &mut self,
        _caller: &Turn,
        _op: &str,
        _target: Option<&ResolvedTarget>,
        _args: &Value,
        scope: &DataScope,
        _cancel: &Token,
    ) -> Result<(u64, DataScope), StepError> {
        Ok((7, scope.clone()))
    }

    fn poll(&mut self, _ticket: &u64) -> EffectOutcome {
        EffectOutcome::Pending
    }
}

struct NoModel;

impl ModelStep for NoModel {
    fn run(
        &mut self,
        _caller: &Turn,
        _prompt: &Value,
        _effort: Effort,
        _tools: &[String],
        _inputs: &[Value],
        _scope: &DataScope,
        _budget: ModelBudget,
    ) -> Result<ModelOutcome, StepError> {
        Err(StepError::Unsupported { capability: "model" })
    }
}

struct NoTargets;

impl TargetResolver for NoTargets {
    fn resolve(
        &mut self,
        _caller: &Turn,
        _op: &str,
        _query: &Value,
        _scope: &DataScope,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        Err(StepError::Unsupported { capability: "resolve_target" })
    }
}

fn trigger() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: 10_000_000,
        max_fires: 64.try_into().unwrap(),
        policy: None,
    }
}

fn click_macro() -> MacroDef {
    MacroDef {
        id: "order".to_string(),
        version: 1,
        name: "order".to_string(),
        description: "a pending click".to_string(),
        owner: "T1".to_string(),
        ring: Ring::Supervisor,
        params: Vec::new(),
        returns: ValueType::Text,
        steps: vec![
            Step {
                id: "tap".to_string(),
                after: Vec::new(),
                output: None,
                rights: RightsSpec::new([Capability::Hid]),
                body: StepBody::Effect(EffectStep {
                    op: "click".to_string(),
                    target: None,
                    args: ValueTemplate::new(json!({})),
                    resources: vec!["pointer".to_string()],
                    high_risk: false,
                }),
            },
            Step {
                id: "done".to_string(),
                after: vec!["tap".to_string()],
                output: None,
                rights: RightsSpec::default(),
                body: StepBody::Return(ReturnStep {
                    value: ValueTemplate::new(json!("ok")),
                }),
            },
        ],
        effects: EffectScope {
            actions: vec!["click".to_string()],
            resources: vec!["pointer".to_string()],
            max_effects: 8,
            allow_high_risk: false,
        },
        data_scope: DataScope::default(),
        budget: MacroBudget {
            max_model_rounds: 0,
            max_program_calls: 0,
            max_effects: 8,
            max_wall_ms: 10_000,
            max_steps: 16,
        },
        lifetime: MacroLifetime::default(),
        required_rights: RightsSpec::new([Capability::Hid]),
    }
}

#[test]
fn hot_path_lookups_and_pending_effect_polls_do_not_allocate() {
    const NOW: u64 = 1_000;

    let mut kernel = Kernel::new(4);
    let reactor_handle = kernel
        .register_in_ring(
            KernelRing::Reactor,
            0,
            Rights::HID | Rights::FIRE,
            trigger(),
        )
        .expect("register the caller");
    let reactor = kernel
        .trigger(reactor_handle, Event::External, NOW, || true)
        .expect("emit the caller round");

    // A program-function lookup by name must not build owned key strings.
    let mut directory = Directory::new();
    directory
        .bind_function("P17", "predict", reactor_handle)
        .bind_route("orders", reactor_handle);
    let route = json!("orders");
    assert_eq!(directory.find_function("P17", "predict"), Some(reactor_handle));
    assert_eq!(directory.find_route(&route), Some(reactor_handle));
    assert_eq!(directory.find_function("P17", "other"), None);
    let before = allocations();
    for _ in 0..16 {
        assert_eq!(directory.find_function("P17", "predict"), Some(reactor_handle));
    }
    let lookups = allocations() - before;
    assert_eq!(lookups, 0, "a function lookup must not allocate key strings");

    // Polling a still-pending effect must not clone the invocation report for
    // the start time that was already recorded by the first advance.
    let mut runner = MacroRunner::new();
    runner
        .publish_approved(click_macro(), 0)
        .expect("publish the macro");
    runner
        .grant(
            None,
            Principal::Trigger(reactor_handle),
            "order",
            1,
            Level::Use,
            0,
        )
        .expect("grant use");
    let id = runner
        .invoke(&reactor, "order", 1, json!({}), NOW)
        .expect("invoke the macro");
    let def = runner
        .get("order", 1)
        .expect("published")
        .def
        .clone();
    let mut steps = StepExecutor::new(&reactor, def, PendingSink, NoModel, NoTargets)
        .with_directory(directory);
    let cell = KernelCell::new(&mut kernel);
    let mut host = steps.bind(cell);
    let progress = host.advance(&mut runner, id, NOW).expect("advance");
    assert_eq!(progress.started, vec!["tap".to_string()]);
    assert!(progress.outcome.is_none(), "the effect is still pending");
    assert_eq!(host.executor().effects_in_flight(), 1);

    let before = allocations();
    for tick in 0..8 {
        let progress = host.poll(&mut runner, NOW + 10 + tick * 10);
        assert!(progress.outcome.is_none());
    }
    let polls = allocations() - before;
    assert_eq!(
        polls, 0,
        "polling a pending effect must not clone the report on every tick"
    );
    assert_eq!(host.executor().effects_in_flight(), 1);
}
