//! T-INT: the unified host, end to end.
//!
//! One process, one host, one Trigger chain, and the host's own resident
//! loop: a program round runs, the signal it sends wakes a model round, that
//! model calls another function while its stream is still open, and the reply
//! enters the context the next round reads. Nothing here starts a second loop
//! beside the host, and nothing opens a browser, a network or a real model.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind},
        state::Status,
    },
    entries::Access,
    host::{
        Host, HostDeps, MonotonicClock, StopHandle,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::{EventBus, EventKind, ObsEvent},
    programs::{Limits, Policy},
    transport::{
        ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

/// The program that sends the signal.
const WAKER: u64 = 31;
/// The program the model calls while its stream is open.
const ANSWER: u64 = 32;

fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

fn done() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn call(id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

/// A program Trigger on a timer, bound to one entry of one program.
fn program_trigger(
    id: u64,
    function: &str,
    first_ms: u64,
    period_ms: u64,
    fires: u32,
) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(fires);
    config.limits.expires_at_us = Some(600_000_000);
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    // An event-driven program keeps running: a round that ends without a
    // renewal must not schedule a confirmation round.
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

/// A program Trigger that only a handle-addressed call reaches.
fn callable_trigger(id: u64, function: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "*".to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(16);
    config.limits.expires_at_us = Some(600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

/// The model Trigger the signal wakes.
fn model_trigger() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "wake".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "look at the screen".to_owned(),
            ..Default::default()
        },
        // The payload of the signal that woke this round: the kernel puts it
        // into the prompt by itself.
        BlockSpec {
            kind: BlockKind::Receipts,
            source: Some("signal".to_owned()),
            ..Default::default()
        },
    ];
    // The actions this round may use; the kernel accepts no action the recipe
    // does not offer.
    config.input.tools.tail = vec!["click".to_owned()];
    config.limits.max_fires = Some(8);
    config.limits.expires_at_us = Some(600_000_000);
    // A round that ends silently waits for the next signal; no Grace round.
    config.lifecycle.renew_mode = RenewMode::Auto;
    // The branch this round commits is the prefix of the next one.
    config.context.follow = true;
    config
}

/// The same model Trigger on a timer, so that the resident loop starts it by
/// itself and no test has to deliver an event from outside.
fn timed_model_trigger() -> TriggerConfig {
    let mut config = model_trigger();
    config.source.kind = SourceKind::Periodic;
    config.source.signal = None;
    config.source.first_ms = Some(0);
    config.source.period_ms = Some(1_000);
    config.limits.max_fires = Some(1);
    // A periodic model Trigger draws from the reserved pool.
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Reserved;
    // A timer Trigger reads no signal payload.
    config
        .input
        .blocks
        .retain(|block| block.source.as_deref() != Some("signal"));
    config
}

struct World {
    host: Host,
    bus: EventBus,
    stop: StopHandle,
    transport: Option<ScriptedTransport>,
    device: Arc<RecordingDevice>,
    log: Arc<Mutex<Vec<String>>>,
}

impl World {
    /// A host with two in-process programs and, when `scripts` is given, a
    /// scripted model transport.
    fn new(scripts: Option<Vec<Vec<Step>>>) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let log = Arc::new(Mutex::new(Vec::new()));

        let wake_log = log.clone();
        let wake = Arc::new(move |ctx: &mut ProgramCtx| {
            wake_log.lock().unwrap().push(format!("wake:{}", ctx.event()));
            // The payload travels with the signal: the kernel hands it to the
            // round it wakes.
            let _ = ctx.signal("wake", json!({"text": "the program says hello"}));
            Ok(())
        });
        let answer_log = log.clone();
        let answer = Arc::new(move |ctx: &mut ProgramCtx| {
            answer_log.lock().unwrap().push(format!("answer:{}", ctx.event()));
            ctx.reply(json!({"answer": 42, "from": "answer"}));
            Ok(())
        });

        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(WAKER, limits()).entry(EntrySpec {
            name: "wake".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(wake),
        }));
        registry.install(ProgramSpec::new(ANSWER, limits()).entry(EntrySpec {
            name: "answer".to_owned(),
            access: Access::Concurrent(2.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(answer),
        }));

        let mut config = HostConfig::default();
        // The two tool Triggers are not part of this chain.
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        // A device that reports no element metadata: the element rules are
        // off, everything else keeps its default. This chain exercises a
        // coordinate click on a synthetic page.
        let mut policy = hyperreactor_kernel::security::Policy::default();
        for rule in [
            hyperreactor_kernel::security::Rule::TargetIdentity,
            hyperreactor_kernel::security::Rule::HitTestMissing,
            hyperreactor_kernel::security::Rule::HitTestFailed,
            hyperreactor_kernel::security::Rule::UnidentifiedTarget,
        ] {
            policy.set(rule, hyperreactor_kernel::security::Mode::Off);
        }
        config.security.policy = policy;

        let transport = scripts.map(ScriptedTransport::new);
        let mut deps = HostDeps::new(device.clone());
        deps.output = Arc::new(RecordingOutput::new());
        deps.programs = registry;
        deps.clock = Arc::new(MonotonicClock::new());
        deps.model = transport
            .clone()
            .map(|transport| Arc::new(transport) as Arc<dyn ModelTransport + Send + Sync>);
        let host = Host::new(config, deps);
        // The device pump answers on its own thread. An effect planned before
        // the host observed the scene cannot be tied to an origin, so the
        // fixture waits for the first observation before the loop starts.
        let mut host = host;
        for _ in 0..2_000 {
            if host.scene().observed {
                break;
            }
            host.step(0);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        let bus = host.bus().clone();
        let stop = host.stop_handle();
        Self {
            host,
            bus,
            stop,
            transport,
            device,
            log,
        }
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
            .expect("the instance is registered")
    }

    /// Run the host's own resident loop until `done` holds on the bus it
    /// writes, then stop it through its own stop handle. An observer thread
    /// reads the bus and stops the loop; the host never leaves this thread.
    fn run_until(&mut self, done: impl Fn(&[ObsEvent]) -> bool + Send + 'static) -> bool {
        let bus = self.bus.clone();
        let stop = self.stop.clone();
        let reached = Arc::new(AtomicBool::new(false));
        let flag = reached.clone();
        let observer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if done(&bus.snapshot(0)) {
                    flag.store(true, Ordering::SeqCst);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.stop();
        });
        self.host.run();
        observer.join().expect("the observer ended");
        reached.load(Ordering::SeqCst)
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.bus
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[test]
fn a_resident_host_runs_a_once_program_without_a_model() {
    let mut world = World::new(None);
    let handle = world.register(0, program_trigger(WAKER, "wake", 0, 1_000, 1));
    assert!(
        world.run_until(|events| events
            .iter()
            .any(|event| event.kind == EventKind::RoundFinished)),
        "the program round finished: {:?}",
        world.bus
            .snapshot(0)
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>()
    );

    // The program ran exactly once, on the host's own loop.
    assert_eq!(world.log(), vec!["wake:1".to_owned()]);
    assert_eq!(world.events(EventKind::RoundStarted).len(), 1);
    assert_eq!(world.events(EventKind::RoundFinished).len(), 1);
    assert!(world.events(EventKind::RoundAborted).is_empty());
    // No model was configured: no model round, no request, no charge.
    assert_eq!(world.host.model_counters(), (0, 0));
    assert_eq!(world.host.kernel().admission_charges(), (0, 0));
    assert!(world.host.llm_rounds().is_empty());
    assert_eq!(
        world.host.kernel().state(handle).map(|state| state.status()),
        Some(Status::Exhausted),
        "the program ran its one round"
    );
    assert!(world.transport.is_none(), "no transport was built");
}

/// A broadcast reaches a tool Trigger by name, and the host refuses it before
/// it can occupy the tool's queue: no program round is enqueued for the tool,
/// nothing stays in flight, and the tool still takes a real call afterwards.
#[test]
fn a_broadcast_a_tool_refuses_never_enters_the_tools_queue() {
    let mut world = World::new(Some(vec![
        vec![
            call(
                "c1",
                "call",
                r#"{"to":"T3","args":{"question":"what is the answer"}}"#,
            ),
            done(),
        ],
        vec![done()],
    ]));
    let model = world.register(0, model_trigger());
    let _waker = world.register(1, program_trigger(WAKER, "wake", 0, 250, 2));
    let callee = world.register(2, callable_trigger(ANSWER, "answer"));
    world.host.bind_tool_handle("answer", callee);
    world
        .host
        .harness_mut()
        .allow(model, callee, "signal")
        .expect("the host grants the call");
    let transport = world.transport.clone().expect("a scripted model");
    let sent = transport.clone();
    assert!(
        world.run_until(move |events| {
            sent.requests().len() >= 2
                && events
                    .iter()
                    .filter(|event| event.kind == EventKind::RoundCommitted)
                    .count()
                    >= 2
        }),
        "both model rounds committed"
    );
    // The waker's broadcast reached the tool by name and was refused.
    let refused = world.events(EventKind::RoundAborted);
    assert!(
        refused.iter().any(|event| event.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("a tool is reachable only through a call"))),
        "the broadcast was refused: {refused:?}"
    );
    // It never entered the queue: the only program round enqueued for the tool
    // is the one the model's real call started.
    let enqueued = world.events(EventKind::ProgramEnqueued);
    assert_eq!(
        enqueued
            .iter()
            .filter(|event| event.data["program"] == json!(ANSWER))
            .count(),
        1,
        "only the call enqueued the tool: {enqueued:?}"
    );
    assert_eq!(
        world
            .log()
            .iter()
            .filter(|entry| entry.starts_with("answer:"))
            .count(),
        1,
        "the tool ran once, for the call: {:?}",
        world.log()
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(callee)
            .map(|state| state.inflight()),
        Some(0),
        "nothing of the tool stays in flight"
    );
}

/// A caller that lost its `signal` right cannot call: the host checks the
/// right before it sets the call grant, so a revocation is never undone by the
/// grant it would otherwise re-set.
#[test]
fn a_caller_whose_signal_right_was_taken_away_cannot_call() {
    let mut world = World::new(Some(vec![vec![
        call(
            "c1",
            "call",
            r#"{"to":"T3","args":{"question":"what is the answer"}}"#,
        ),
        done(),
    ]]));
    let model = world.register(0, model_trigger());
    let _waker = world.register(1, program_trigger(WAKER, "wake", 0, 250, 1));
    let callee = world.register(2, callable_trigger(ANSWER, "answer"));
    world.host.bind_tool_handle("answer", callee);
    world
        .host
        .harness_mut()
        .allow(model, callee, "signal")
        .expect("the host grants the call");
    // The caller's own `signal` right goes away before it issues the call.
    assert!(world.host.kernel_mut().revoke(
        None,
        model,
        hyperreactor_kernel::Rights::SIGNAL,
        |_, _, _| true
    ));
    assert!(
        world.run_until(move |events| events.iter().any(|event| {
            event.kind == EventKind::RoundFinished && event.trigger == Some(model)
        })),
        "the round finished"
    );
    let refused = world.events(EventKind::Other("intent.refused".to_owned()));
    assert!(
        refused.iter().any(|event| event.data["op"] == "call"),
        "the call was refused: {refused:?}"
    );
    // No child round, no program round, no tool invocation.
    assert!(
        world
            .log()
            .iter()
            .all(|entry| !entry.starts_with("answer:")),
        "the tool did not run: {:?}",
        world.log()
    );
    assert!(
        world
            .events(EventKind::ProgramEnqueued)
            .iter()
            .all(|event| event.data["program"] != json!(ANSWER)),
        "nothing was enqueued for the tool"
    );
}

#[test]
fn a_signal_from_a_program_wakes_a_model_that_calls_a_function_on_its_stream() {
    let mut world = World::new(Some(vec![
        vec![
            call(
                "c1",
                "call",
                r#"{"to":"T3","args":{"question":"what is the answer"}}"#,
            ),
            call("c2", "click", r#"{"x":10,"y":20}"#),
            done(),
        ],
        vec![done()],
    ]));
    let model = world.register(0, model_trigger());
    let _waker = world.register(1, program_trigger(WAKER, "wake", 0, 250, 2));
    let callee = world.register(2, callable_trigger(ANSWER, "answer"));
    // The callee answers a call and nothing else: a named signal must not
    // reach it, exactly as a tool Trigger is reachable only through a call.
    world.host.bind_tool_handle("answer", callee);
    // The host grants the model Trigger the right to call the callee.
    world
        .host
        .harness_mut()
        .allow(model, callee, "signal")
        .expect("the host grants the call");

    let transport = world.transport.clone().expect("a scripted model");
    let sent = transport.clone();
    let reached = world.run_until(move |events| {
        sent.requests().len() >= 2
            && events
                .iter()
                .filter(|event| event.kind == EventKind::RoundCommitted)
                .count()
            >= 2
    });
    assert!(
        reached,
        "two model rounds were sent and committed: {:?}",
        world.bus
            .snapshot(0)
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>()
    );

    let requests = transport.requests();
    assert!(requests.len() >= 2, "two model rounds were sent");

    // 1. The signal carried its payload: the kernel put it into the prompt.
    let first_text = text_of(&requests[0]);
    assert!(
        first_text.contains("the program says hello"),
        "the payload of the signal reached the prompt: {first_text}"
    );
    assert!(
        first_text.contains("look at the screen"),
        "the configured text block is there too: {first_text}"
    );

    // 2. The model called another function while its stream was open, and the
    //    callee ran on the same host.
    assert!(
        world.log().iter().any(|entry| entry.starts_with("answer:")),
        "the callee ran: {:?}",
        world.log()
    );
    let started = world.events(EventKind::ProgramStarted);
    assert!(
        started
            .iter()
            .any(|event| event.data["function"] == "answer"),
        "the call reached the program round of the callee: {started:?}"
    );

    // 3. The reply of that call entered the context the next round reads.
    let reply = function_call_output(&requests[1]).expect("the branch carries the tool result");
    assert_eq!(
        reply,
        json!({"answer": 42, "from": "answer"}),
        "the receipt of the call is the tool result of the branch"
    );

    // 4. The same Trigger, the same generation, and a resource receipt.
    let fired = world.events(EventKind::TriggerFired);
    assert!(
        fired
            .iter()
            .filter(|event| event.trigger == Some(model))
            .count()
            >= 2,
        "both rounds belong to the model Trigger: {fired:?}"
    );
    assert_eq!(world.host.harness().resolve("T1"), Ok(model), "one generation");
    let receipts: Vec<_> = world
        .host
        .kernel()
        .receipts(model, 0, u64::MAX)
        .cloned()
        .collect();
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt.method.name() == "click"),
        "the click of the first round left a receipt: {receipts:?}"
    );
    assert!(
        !world.events(EventKind::EffectApplied).is_empty(),
        "the effect of the model round reached the device"
    );
    // Nothing was refused on the way.
    let refused = world.events(EventKind::Other("intent.refused".to_owned()));
    assert!(refused.is_empty(), "nothing was refused: {refused:?}");
}

/// The official assembly installs the action catalog, so a Trigger that
/// declares `click` gets a click that reaches the device and leaves a receipt.
/// No test installs the catalog by hand any more.
#[test]
fn an_authorized_click_of_the_official_assembly_reaches_the_device() {
    let mut world = World::new(Some(vec![vec![
        call("c1", "click", r#"{"x":10,"y":20}"#),
        done(),
    ]]));
    let model = world.register(0, timed_model_trigger());
    assert!(
        world.run_until(move |events| events.iter().any(|event| {
            event.kind == EventKind::RoundFinished && event.trigger == Some(model)
        })),
        "the round finished"
    );
    // The effect, not only the round: it was queued, dispatched and applied.
    assert_eq!(world.events(EventKind::EffectQueued).len(), 1);
    assert_eq!(world.events(EventKind::EffectDispatched).len(), 1);
    assert_eq!(world.events(EventKind::EffectApplied).len(), 1);
    assert_eq!(world.device.acts().len(), 1, "one act reached the device");
    let receipts: Vec<_> = world
        .host
        .kernel()
        .receipts(model, 0, u64::MAX)
        .cloned()
        .collect();
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt.method.name() == "click" && receipt.reported_success),
        "the click left a successful receipt: {receipts:?}"
    );
    assert!(
        world
            .events(EventKind::Other("intent.refused".to_owned()))
            .is_empty(),
        "nothing was refused"
    );
}

/// A Trigger that declares no action gets none: the kernel refuses the
/// command, and nothing reaches the device.
#[test]
fn a_click_the_trigger_does_not_offer_is_refused_without_a_device_side_effect() {
    let mut world = World::new(Some(vec![vec![
        call("c1", "click", r#"{"x":10,"y":20}"#),
        done(),
    ]]));
    let mut config = timed_model_trigger();
    config.input.tools.tail.clear();
    let model = world.register(0, config);
    assert!(
        world.run_until(move |events| events.iter().any(|event| {
            event.kind == EventKind::RoundFinished && event.trigger == Some(model)
        })),
        "the round finished: {:?}",
        world
            .bus
            .snapshot(0)
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>()
    );
    let refused = world.events(EventKind::Other("intent.refused".to_owned()));
    assert_eq!(refused.len(), 1, "the command was refused: {refused:?}");
    assert_eq!(refused[0].data["op"], "click");
    // No device side effect at all: no act, no dispatch, no receipt.
    assert!(world.device.acts().is_empty());
    assert!(world.events(EventKind::EffectDispatched).is_empty());
    assert!(world.events(EventKind::EffectApplied).is_empty());
    assert!(
        world
            .host
            .kernel()
            .receipts(model, 0, u64::MAX)
            .next()
            .is_none(),
        "the refused command left no receipt"
    );
}

/// Every text part of a request, joined.
fn text_of(request: &hyperreactor_kernel::transport::ModelRequest) -> String {
    request
        .input
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The parsed output of the first `function_call_output` of a request.
fn function_call_output(request: &hyperreactor_kernel::transport::ModelRequest) -> Option<Value> {
    request
        .input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| &item["output"])
        .chain(
            request
                .input
                .iter()
                .filter_map(|item| item["content"].as_array())
                .flatten()
                .filter(|part| part["type"] == "function_call_output")
                .map(|part| &part["output"]),
        )
        .find_map(|output| output.as_str())
        .and_then(|output| serde_json::from_str::<Value>(output).ok())
}
