//! T6/T8: legacy macro step dependencies and cross-round attribution.
//!
//! Every case runs through the formal Host (scripted/manual model transport and
//! RecordingDevice); no private macro helper is called directly.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::DeviceRequest,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, ProgramRef, Protocol, RenewMode, RpmClass,
            SignalSpec, SourceKind, TargetKind, Tools,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        macro_host::{MODEL_CALL_PAYLOAD_MAX_BYTES, MODEL_EVENT_MAX_BYTES, MODEL_EVENT_QUEUE_CAPACITY, MODEL_EVENT_QUEUE_MAX_BYTES, MODEL_EVENT_QUEUE_MAX_EVENT_BYTES, MODEL_GLOBAL_PAYLOAD_MAX_BYTES},
        llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        payload_budget::{HostAcceptedPayloadBudget, HOST_ACCEPTED_PAYLOAD_MAX_BYTES},
        config::{AdmissionConfig, HostConfig, SymbolConfig as HCfgSymbol},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{ActScript, RecordingDevice, RecordingOutput, scene},
    },
    macros::Principal,
    obs::{
        EventKind, ObsEvent, Projection, Summary,
        report::{EffectStatus, LatencyReport},
    },
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use test_security_policy::open_policy;

const NOW: u64 = 1_000_000;
const MS: u64 = 1_000;
const BOUND: Duration = Duration::from_secs(10);

fn model_trigger(channel: &str, protocol: Protocol, tail: Vec<&str>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = protocol;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "act as instructed".to_owned(),
        ..Default::default()
    }];
    config.input.tools = Tools {
        core: true,
        tail: tail.into_iter().map(str::to_owned).collect(),
    };
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config
}

fn program_trigger(program: u64, function: &str, call_only: bool) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "*".to_owned(),
    });
    if call_only {
        config.source.call_only = Some(true);
    }
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: program,
        version: None,
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(1000);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn limits() -> ProgramLimits {
    ProgramLimits {
        concurrency: std::num::NonZeroUsize::MAX,
        pending_per_trigger: std::num::NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

fn symbols_config(entries: Vec<(&str, &str, &str, Value)>) -> Vec<HCfgSymbol> {
    entries
        .into_iter()
        .map(|(name, code, label, action)| HCfgSymbol {
            name: name.to_owned(),
            code: code.to_owned(),
            label: label.to_owned(),
            action,
        })
        .collect()
}

/// Program 41 `scan` replies (a program step waits for its reply); 42 `receive`
/// is a signal sink; 43 `slow` blocks until its gate so a revocation can be
/// delivered while the first step is still running.
fn registry(log: Arc<Mutex<Vec<String>>>, gate: Option<Arc<AtomicBool>>) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    let scan_log = log.clone();
    let scan = Arc::new(move |ctx: &mut ProgramCtx| {
        scan_log
            .lock()
            .unwrap()
            .push("program:scan".to_owned());
        ctx.reply(json!({"program": "scan", "ok": true}));
        Ok(())
    });
    registry.install(
        ProgramSpec::new(41, limits()).entry(EntrySpec {
            name: "scan".to_owned(),
            access: Access::Concurrent(std::num::NonZeroUsize::new(4).unwrap()),
            default: ProgramPolicy::Parallel,
            rights: Rights::ALL,
            body: Body::Thread(scan),
        }),
    );
    let signal_log = log.clone();
    let receive = Arc::new(move |ctx: &mut ProgramCtx| {
        signal_log
            .lock()
            .unwrap()
            .push("program:signal".to_owned());
        ctx.reply(json!({"received": true}));
        Ok(())
    });
    registry.install(
        ProgramSpec::new(42, limits()).entry(EntrySpec {
            name: "receive".to_owned(),
            access: Access::Concurrent(std::num::NonZeroUsize::new(4).unwrap()),
            default: ProgramPolicy::Parallel,
            rights: Rights::ALL,
            body: Body::Thread(receive),
        }),
    );
    let slow_log = log.clone();
    let slow = Arc::new(move |ctx: &mut ProgramCtx| {
        slow_log.lock().unwrap().push("slow:start".to_owned());
        let deadline = Instant::now() + BOUND;
        while gate.as_ref().is_some_and(|gate| !gate.load(Ordering::SeqCst))
            && !ctx.cancelled()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Some(gate) = &gate {
            gate.store(true, Ordering::SeqCst);
        }
        slow_log.lock().unwrap().push("slow:done".to_owned());
        ctx.reply(json!({"ok": true}));
        Ok(())
    });
    registry.install(
        ProgramSpec::new(43, limits()).entry(EntrySpec {
            name: "slow".to_owned(),
            access: Access::Concurrent(std::num::NonZeroUsize::new(4).unwrap()),
            default: ProgramPolicy::Parallel,
            rights: Rights::ALL,
            body: Body::Thread(slow),
        }),
    );
    registry
}

#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    cancels: Arc<Mutex<Vec<CancelToken>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        self.cancels.lock().unwrap().push(cancel);
        self.sinks.lock().unwrap().push(sink);
    }
}

impl ManualTransport {
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn sink(&self, index: usize) -> EventSink {
        let deadline = Instant::now() + BOUND;
        loop {
            if let Some(sink) = self.sinks.lock().unwrap().get(index) {
                return sink.clone();
            }
            assert!(Instant::now() < deadline, "stream {index} did not start");
            std::thread::sleep(Duration::from_micros(300));
        }
    }

    /// The transport-side cancellation token of one stream. The stream's
    /// cancel token is the one its caller-side transport clone shares.
    fn cancel(&self, index: usize) -> CancelToken {
        let deadline = Instant::now() + BOUND;
        loop {
            if let Some(cancel) = self.cancels.lock().unwrap().get(index) {
                return cancel.clone();
            }
            assert!(Instant::now() < deadline, "stream {index} did not start");
            std::thread::sleep(Duration::from_micros(300));
        }
    }

    /// Drop the transport's sending end of one stream without a terminal
    /// event, so the receiver sees the channel disconnected.
    fn drop_sink(&self, index: usize) {
        let mut sinks = self.sinks.lock().unwrap();
        assert!(index < sinks.len(), "stream {index} did not start");
        sinks.remove(index);
    }
}

struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: ManualTransport,
    now: u64,
}

impl Rig {
    fn new(symbols: Vec<HCfgSymbol>, registry: ProgramRegistry) -> Self {
        Self::with_config(symbols, registry, |_| {})
    }

    fn with_config(
        symbols: Vec<HCfgSymbol>,
        registry: ProgramRegistry,
        configure: impl FnOnce(&mut HostConfig),
    ) -> Self {
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.symbols = symbols;
        config.security.policy = open_policy();
        configure(&mut config);
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let transport = ManualTransport::default();
        let output = Arc::new(RecordingOutput::new());
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.output = output.clone();
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(transport.clone()));
        deps.programs = registry;
        let mut host = Host::new(config, deps);
        let mut now = NOW;
        let deadline = Instant::now() + BOUND;
        while !host.scene().observed {
            assert!(Instant::now() < deadline, "host observed the initial scene");
            now += MS;
            host.step(now);
            std::thread::sleep(Duration::from_micros(300));
        }
        Self {
            host,
            device,
            transport,
            now,
        }
    }

    fn register(&mut self, slot: usize, ring: Ring, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, ring, Rights::ALL, Arc::new(config), self.now)
            .expect("trigger is registered")
    }

    fn fire(&mut self, channel: &str) {
        let now = self.now;
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            now,
        );
    }

    fn step(&mut self) {
        self.now += MS;
        self.host.step(self.now);
    }

    fn until(&mut self, mut done: impl FnMut(&Rig) -> bool) -> bool {
        let deadline = Instant::now() + BOUND;
        loop {
            if done(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.step();
            std::thread::sleep(Duration::from_micros(300));
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.transport.requests()
    }

    fn events(&self, name: &str) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::Other(name.to_owned()))
            .collect()
    }

    fn refused(&self) -> Vec<ObsEvent> {
        self.events("intent.refused")
    }
}

fn done() -> TransportEvent {
    TransportEvent::Completed { usage: None }
}

fn args_done(call_id: &str, name: &str, arguments: Value) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
    }
}

const STATIC_CLICK: &str = "static_x";

fn standard_rig(registry: ProgramRegistry) -> (Rig, Handle) {
    standard_rig_with_fires(registry, 1, 1)
}

fn standard_rig_with_fires(
    registry: ProgramRegistry,
    ring1_fires: u32,
    ring2_fires: u32,
) -> (Rig, Handle) {
    let symbols = symbols_config(vec![(
        STATIC_CLICK,
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, registry);
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(ring1_fires);
    ring1.lifecycle.renew_mode = if ring1_fires > 1 { RenewMode::Auto } else { RenewMode::Explicit };
    let _t1 = rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec![STATIC_CLICK]);
    ring2.limits.max_fires = Some(ring2_fires);
    ring2.lifecycle.renew_mode = if ring2_fires > 1 { RenewMode::Auto } else { RenewMode::Explicit };
    let t2 = rig.register(1, Ring::Reactor, ring2);
    let t3 = rig.register(2, Ring::Reactor, program_trigger(42, "receive", false));
    let _t4 = rig.register(3, Ring::Reactor, program_trigger(41, "scan", true));
    let _t5 = rig.register(4, Ring::Reactor, program_trigger(43, "slow", true));
    rig.host
        .harness_mut()
        .allow(t2, t3, "signal")
        .expect("Ring 2 may signal the receiver");
    (rig, t2)
}

/// Send one Ring 1 `define` through the model tool path and return the request index.
fn define_legacy(rig: &mut Rig, steps: Value, code: &str) -> usize {
    let index = rig.requests().len();
    rig.fire("r1");
    assert!(
        rig.until(|rig| rig.requests().len() == index + 1 && rig.host.llm_rounds().len() == 1),
        "Ring 1 request started"
    );
    let sink = rig.transport.sink(index);
    assert!(sink.send(args_done(
        &format!("define-{index}"),
        "define",
        json!({"target": "T2", "code": code, "steps": steps}),
    )));
    assert!(sink.send(done()));
    index
}

/// Send one rich `define` spec through the Ring 1 Functions tool path.
fn define_rich(rig: &mut Rig, spec: Value) -> usize {
    let index = rig.requests().len();
    rig.fire("r1");
    assert!(
        rig.until(|rig| rig.requests().len() == index + 1 && rig.host.llm_rounds().len() == 1),
        "Ring 1 rich define request started"
    );
    let sink = rig.transport.sink(index);
    assert!(sink.send(args_done(&format!("rich-{index}"), "define", spec)));
    assert!(sink.send(done()));
    index
}
/// Invoke the character bound to T2 through a Ring 2 Symbols round; return the
/// stream index so the caller can finish the caller model round.
fn invoke_symbol(rig: &mut Rig, character: &str) -> usize {
    let index = rig.requests().len();
    rig.fire("r2");
    assert!(
        rig.until(|rig| rig.requests().len() == index + 1 && rig.host.llm_rounds().len() == 1),
        "Ring 2 request started"
    );
    let sink = rig.transport.sink(index);
    assert!(sink.send(TransportEvent::TextDelta(character.to_owned())));
    index
}

fn finish_caller(rig: &mut Rig, index: usize) {
    assert!(rig.transport.sink(index).send(done()));
    assert!(
        rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()),
        "caller round settled; refused={:?}",
        rig.refused()
    );
}


/// A rich macro with one model step that returns the collected text. The
/// prompt is `id` and the bind code is `code`, so a test can tell two
/// concurrent requests and their results apart.
fn model_macro_spec(id: &str, code: &str, wall_ms: u64) -> Value {
    json!({
        "macro": {
            "id": id,
            "version": 1,
            "name": format!("model macro {id}"),
            "description": "non-blocking model step test macro",
            "owner": "T1",
            "ring": "supervisor",
            "params": [],
            "returns": "text",
            "steps": [
                {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"},
                 "body": {"kind": "model", "prompt": id, "effort": "low", "tools": [], "inputs": []}},
                {"id": "return", "after": ["ask"], "rights": [],
                 "body": {"kind": "return", "value": {"$step": "ask"}}}
            ],
            "effects": {"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false},
            "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
            "budget": {"max_model_rounds": 1, "max_program_calls": 0, "max_effects": 0, "max_wall_ms": wall_ms, "max_steps": 4},
            "lifetime": {"ttl_ms": 600000, "max_invocations": 100},
            "required_rights": ["inference"]
        },
        "bind": {"target": "T2", "code": code},
        "grant": ["T2"]
    })
}

/// Publish one model macro through the formal Ring 1 rich `define` path and
/// wait until the publishing round and macro are both settled.
fn define_model_macro(rig: &mut Rig, id: &str, code: &str, wall_ms: u64) {
    let published = rig.events("macro.published").len();
    define_rich(rig, model_macro_spec(id, code, wall_ms));
    assert!(
        rig.until(|rig| rig.events("macro.published").len() == published + 1 && rig.host.llm_rounds().is_empty()),
        "model macro {id} published: {:?}",
        rig.refused()
    );
}

/// One model response whose terminal receipt carries provider usage.
fn done_with_usage(input_tokens: u64, output_tokens: u64) -> TransportEvent {
    TransportEvent::Completed {
        usage: Some(json!({"input_tokens": input_tokens, "output_tokens": output_tokens})),
    }
}

fn log_contains(log: &Arc<Mutex<Vec<String>>>, prefix: &str) -> bool {
    log.lock().unwrap().iter().any(|line| line.starts_with(prefix))
}

fn macro_step_started(rig: &Rig, step: &str) -> Option<ObsEvent> {
    rig.events("macro.step")
        .into_iter()
        .find(|event| {
            event.data["started"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == step))
        })
}

#[test]
fn legacy_after_waits_for_click_receipt_before_signal() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    rig.device.hold_acts(true);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"signal": {"to": "T3", "payload": {"go": true}}, "after": [0]}
        ]),
        "A",
    );
    assert!(
        rig.until(|rig| !rig.events("macro.published").is_empty()),
        "legacy macro published: refused={:?}",
        rig.refused()
    );
    let def = rig
        .host
        .macro_runner()
        .get("T2.A", 1)
        .expect("v1 published")
        .def
        .clone();
    let after: Vec<Vec<String>> = def.steps.iter().map(|step| step.after.clone()).collect();
    assert_eq!(
        after,
        vec![
            vec![],
            vec!["s0".to_owned()],
            vec!["s0".to_owned(), "s1".to_owned()],
        ],
        "explicit dependency reaches the translated definition"
    );
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(
        rig.until(|rig| rig.device.held() == 1 && rig.device.acts().len() == 1),
        "the click reached the device and is waiting for its receipt"
    );
    // Give the host several passes while the click has no receipt. The
    // dependent signal must not be delivered, and its step must not start.
    for _ in 0..8 {
        rig.step();
    }
    assert!(
        !log_contains(&log, "program:signal"),
        "signal after [0] must wait for the click receipt: {:?}",
        log.lock().unwrap()
    );
    assert!(macro_step_started(&rig, "s1").is_none(), "s1 did not start while s0 is pending");
    assert!(rig.events("macro.finished").is_empty(), "the macro cannot finish while s0 is pending");
    rig.device.start_acts();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1 && log_contains(&log, "program:signal")),
        "macro settled and its signal receiver ran after the receipt: refused={:?}",
        rig.refused()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    let events = rig.host.bus().snapshot(0);
    let applied = events
        .iter()
        .find(|event| event.kind == EventKind::EffectApplied)
        .expect("effect.applied");
    let s1_start = macro_step_started(&rig, "s1").expect("s1 started");
    let finished = rig.events("macro.finished")[0].clone();
    assert!(applied.seq < s1_start.seq, "s1 starts only after the applied receipt: {} < {}", applied.seq, s1_start.seq);
    assert!(s1_start.seq < finished.seq, "the signal step settles before the macro returns");
    finish_caller(&mut rig, caller);
    assert!(rig.refused().is_empty(), "no refusal: {:?}", rig.refused());
}

#[test]
fn legacy_after_accepts_step_ids_and_independent_steps_stay_parallel() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    rig.device.hold_acts(true);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"program": {"program": "41", "function": "scan", "args": [1]}, "after": ["s0"]},
            {"signal": {"to": "T3", "payload": {"go": true}}}
        ]),
        "A",
    );
    assert!(
        rig.until(|rig| !rig.events("macro.published").is_empty()),
        "legacy macro published: refused={:?}",
        rig.refused()
    );
    let def = rig.host.macro_runner().get("T2.A", 1).expect("v1 published").def.clone();
    let after: Vec<Vec<String>> = def.steps.iter().map(|step| step.after.clone()).collect();
    assert_eq!(
        after,
        vec![vec![], vec!["s0".to_owned()], vec![], vec!["s0".to_owned(), "s1".to_owned(), "s2".to_owned()]],
        "string step ids are accepted and steps without `after` keep no dependencies"
    );
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(
        rig.until(|rig| rig.device.held() == 1 && rig.device.acts().len() == 1),
        "the click is held with no receipt"
    );
    assert!(
        rig.until(|_rig| log_contains(&log, "program:signal")),
        "the unrelated signal ran in parallel while the click waited: {:?}",
        log.lock().unwrap()
    );
    for _ in 0..6 {
        rig.step();
    }
    assert!(
        !log_contains(&log, "program:scan"),
        "the program step after [\"s0\"] waits for the click success: {:?}",
        log.lock().unwrap()
    );
    assert!(rig.events("macro.finished").is_empty(), "the return step waits for every step");
    rig.device.start_acts();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1 && log_contains(&log, "program:scan")),
        "dependent program ran after the receipt: refused={:?}",
        rig.refused()
    );
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    finish_caller(&mut rig, caller);
    assert!(rig.refused().is_empty(), "no refusal: {:?}", rig.refused());
}

#[test]
fn a_model_macro_settles_the_first_click_before_dispatching_a_queued_sibling() {
    use hyperreactor_kernel::host::llm::ModelState;
    for draining in [false, true] {
        for cause in ["rejected", "applied", "revoked"] {
            let (mut rig, t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
            rig.device.hold_acts(true);
            define_legacy(
                &mut rig,
                json!([
                    {"click": {"x": 30, "y": 40}},
                    {"click": {"x": 50, "y": 60}}
                ]),
                "A",
            );
            assert!(rig.until(|r| !r.events("macro.published").is_empty()));
            assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
            let caller = invoke_symbol(&mut rig, "A");
            assert!(rig.until(|r| r.device.held() == 1));
            assert_eq!(rig.device.acts().len(), 1);
            if draining {
                assert!(rig.transport.sink(caller).send(done()));
                assert!(rig.until(|r| {
                    r.host
                        .llm_rounds()
                        .iter()
                        .any(|round| round.state == ModelState::Draining)
                }));
            } else {
                assert_eq!(rig.host.llm_rounds()[0].state, ModelState::Streaming);
            }
            let first = rig.device.held_tickets()[0];
            assert!(rig.device.start_held(first));
            if cause == "revoked" {
                let grant =
                    rig.host
                        .macro_runner()
                        .grants()
                        .list(Principal::Trigger(t2), "T2.A", 1)[0]
                        .id;
                rig.host.macro_runner_mut().revoke(None, grant).unwrap();
            }
            rig.device.hold_acts(false);
            assert!(rig.device.answer_held(
                first,
                if cause == "rejected" {
                    ActScript::rejected("first failed")
                } else {
                    ActScript::applied()
                }
            ));
            assert!(rig.until(|r| !r.events("macro.finished").is_empty()));
            let finished = rig.events("macro.finished");
            assert_eq!(finished.len(), 1);
            let ledger = &finished[0].data["derived_effect_ledger"];
            assert_eq!(ledger["queued"], 2);
            if cause == "revoked" {
                assert_eq!(finished[0].data["kind"], "cancelled");
                assert_eq!(rig.device.acts().len(), 1, "draining={draining}: {ledger}");
                assert_eq!(ledger["dispatched"], 1);
                assert_eq!(ledger["applied"], 1);
                assert_eq!(ledger["rejected"], 1);
            } else if cause == "rejected" {
                assert_eq!(finished[0].data["kind"], "failed");
                assert_eq!(rig.device.acts().len(), 1, "draining={draining}: {ledger}");
                assert_eq!(ledger["dispatched"], 1);
                assert_eq!(ledger["rejected"], 2);
            } else {
                assert_eq!(finished[0].data["kind"], "returned");
                assert_eq!(rig.device.acts().len(), 2);
                assert_eq!(ledger["applied"], 2);
            }
            if !draining {
                finish_caller(&mut rig, caller);
            } else {
                assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
            }
        }
    }
}

#[test]
fn a_model_macro_settles_an_inline_refusal_before_submitting_the_next_click() {
    let (mut rig, _) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 20000, "y": 40}},
            {"click": {"x": 50, "y": 60}}
        ]),
        "A",
    );
    assert!(rig.until(|r| !r.events("macro.published").is_empty()));
    assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|r| !r.events("macro.finished").is_empty()));
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "failed");
    let ledger = &finished[0].data["derived_effect_ledger"];
    assert_eq!(ledger["queued"], 2);
    assert_eq!(rig.device.acts().len(), 0, "second click escaped: {ledger}");
    assert_eq!(ledger["dispatched"], 1);
    assert_eq!(ledger["rejected"], 2);
    finish_caller(&mut rig, caller);
}

#[test]
fn legacy_rejected_click_skips_dependent_signal_and_fails_macro() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    rig.device.script([ActScript::rejected("device said no")]);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"signal": {"to": "T3", "payload": {"go": true}}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "macro settles failed: refused={:?}", rig.refused());
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":1,"uncertain":0}), "device rejection is one queued/dispatched/rejected terminal");
    let outcome = finished.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains("Unreachable"), "the return waits on skipped steps: {outcome}");
    let steps = finished.data["steps"].to_string();
    assert!(steps.contains("s0") && steps.contains("Failed"), "s0 records the rejected device outcome: {steps}");
    assert!(steps.contains("DependencyFailed"), "s1 is skipped because its dependency failed: {steps}");
    assert!(!log_contains(&log, "program:signal"), "dependent signal was never delivered");
    for _ in 0..8 {
        rig.step();
    }
    assert_eq!(rig.device.acts().len(), 1, "the rejected click is never replayed");
    finish_caller(&mut rig, caller);
    assert!(rig.refused().iter().any(|event| event.data["reason"].as_str().is_some_and(|r| r.contains("macro failed"))), "the caller sees the failed macro: {:?}", rig.refused());
}

#[test]
fn legacy_uncertain_click_is_never_replayed_and_skips_dependent_signal() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    rig.device.script([ActScript::uncertain("receipt lost")]);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"signal": {"to": "T3", "payload": {"go": true}}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "macro settles failed: refused={:?}", rig.refused());
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":0,"uncertain":1}), "unknown device receipt stays uncertain, never rejected");
    let outcome = finished.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains("Unreachable"), "the macro cannot return after an uncertain dependency: {outcome}");
    let steps = finished.data["steps"].to_string();
    assert!(steps.contains("s0") && steps.contains("Uncertain"), "the uncertain effect is recorded, not promoted to success: {steps}");
    assert!(steps.contains("DependencyFailed"), "the dependent signal is skipped: {steps}");
    assert!(!log_contains(&log, "program:signal"), "a dependent signal never runs on an unknown outcome");
    for _ in 0..10 {
        rig.step();
    }
    assert_eq!(rig.device.acts().len(), 1, "an uncertain click is never replayed");
    finish_caller(&mut rig, caller);
}

#[test]
fn legacy_revoked_grant_cancels_unstarted_dependent_signal() {
    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, t2) = standard_rig(registry(log.clone(), Some(gate.clone())));
    define_legacy(
        &mut rig,
        json!([
            {"program": {"program": "43", "function": "slow", "args": []}},
            {"signal": {"to": "T3", "payload": {"go": true}}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|_rig| log_contains(&log, "slow:start")), "the program step started and blocks on its gate");
    assert!(macro_step_started(&rig, "s0").is_some(), "s0 is running");
    assert!(macro_step_started(&rig, "s1").is_none(), "s1 waits for the program reply");
    assert!(!log_contains(&log, "program:signal"), "the dependent signal has not started");
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "T2.A", 1)
        .into_iter()
        .next()
        .expect("T2 holds the use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("host revokes the use grant");
    rig.step();
    gate.store(true, Ordering::SeqCst);
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "cancelled macro settles: finished={:?} refused={:?}",
        rig.events("macro.finished"),
        rig.refused()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "cancelled", "{}", finished.data);
    let outcome = finished.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains("GrantRevoked"), "revocation cancels the invocation: {outcome}");
    let steps = finished.data["steps"].to_string();
    assert!(steps.contains("Skipped(Aborted)"), "unstarted dependent signal is aborted: {steps}");
    assert!(!log_contains(&log, "program:signal"), "the dependent signal never runs after revocation");
    assert!(rig.device.acts().is_empty(), "no device effect is submitted");
    finish_caller(&mut rig, caller);
    assert!(rig.refused().iter().any(|event| event.data["reason"].as_str().is_some_and(|r| r.contains("cancelled"))), "the caller sees the cancellation: {:?}", rig.refused());
}

#[test]
fn legacy_capture_after_click_is_requested_only_after_the_receipt() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log, None));
    rig.device.hold_acts(true);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"capture": {}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.device.held() == 1 && rig.device.acts().len() == 1), "the click is held at the device");
    let captures_before = rig
        .device
        .requests()
        .iter()
        .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
        .count();
    assert_eq!(captures_before, 0, "a capture of the pre-click scene must not be requested");
    rig.device.start_acts();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "the macro settles after the capture: refused={:?}",
        rig.refused()
    );
    let requests = rig.device.requests();
    let first_capture = requests
        .iter()
        .position(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
        .expect("the capture was requested after the click");
    let first_act = requests
        .iter()
        .position(|(_, request, _)| matches!(request, DeviceRequest::Act(_)))
        .expect("the click was requested");
    assert!(first_act < first_capture, "the click precedes the capture request");
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned", "{}", rig.events("macro.finished")[0].data);
    let events = rig.host.bus().snapshot(0);
    let applied = events
        .iter()
        .find(|event| event.kind == EventKind::EffectApplied && event.data["op"] == "click")
        .expect("click applied");
    let s1_start = macro_step_started(&rig, "s1").expect("capture step started");
    assert!(applied.seq < s1_start.seq, "capture starts only after the click receipt: {} < {}", applied.seq, s1_start.seq);
    finish_caller(&mut rig, caller);
    assert!(rig.refused().is_empty(), "no refusal: {:?}", rig.refused());
}

#[test]
fn legacy_unrepresentable_or_invalid_dependencies_are_refused_without_side_effects() {
    let cases: Vec<(&str, Value, Vec<&str>)> = vec![
        (
            "unknown index",
            json!([
                {"click": {"x": 1, "y": 2}},
                {"signal": {"to": "T3", "payload": {}}, "after": [5]}
            ]),
            vec!["unknown step index 5", "indexes start at 0"],
        ),
        (
            "unknown id",
            json!([
                {"click": {"x": 1, "y": 2}},
                {"signal": {"to": "T3", "payload": {}}, "after": ["s9"]}
            ]),
            vec!["unknown step `s9`", "full macro form"],
        ),
        (
            "non-array after",
            json!([
                {"click": {"x": 1, "y": 2}},
                {"signal": {"to": "T3", "payload": {}}, "after": "s0"}
            ]),
            vec!["`after` must be an array"],
        ),
        (
            "wrong entry type",
            json!([
                {"click": {"x": 1, "y": 2}},
                {"signal": {"to": "T3", "payload": {}}, "after": [true]}
            ]),
            vec!["must be zero-based step indexes or ids"],
        ),
        (
            "self cycle",
            json!([{"click": {"x": 1, "y": 2}, "after": [0]}]),
            vec!["dependency cycle", "s0"],
        ),
        (
            "two-step cycle",
            json!([
                {"click": {"x": 1, "y": 2}, "after": [1]},
                {"signal": {"to": "T3", "payload": {}}, "after": [0]}
            ]),
            vec!["dependency cycle"],
        ),
        (
            "legacy wait",
            json!([{"wait": {"ms": 100}}]),
            vec!["wait", "full macro form"],
        ),
        (
            "legacy any",
            json!([
                {"any": {"ids": [1], "count": 1}},
                {"signal": {"to": "T3", "payload": {}}, "after": [0]}
            ]),
            vec!["any", "full macro form"],
        ),
        (
            "extra step field",
            json!([{"click": {"x": 1, "y": 2}, "id": "x"}]),
            vec!["macro step 0", "exactly one operation", "full macro form"],
        ),
        (
            "extra step field beside after",
            json!([
                {"click": {"x": 1, "y": 2}, "id": "x", "after": []},
                {"signal": {"to": "T3", "payload": {}}, "after": [0]}
            ]),
            vec!["macro step 0", "exactly one operation", "optional `after` list"],
        ),
        (
            "two operations in one legacy step",
            json!([{"click": {"x": 1, "y": 2}, "move": {"x": 3, "y": 4}}]),
            vec!["macro step 0", "exactly one operation", "full macro form"],
        ),
        (
            "non-object legacy step",
            json!([42]),
            vec!["macro step 0", "not an object"],
        ),
    ];
    for (label, steps, fragments) in cases {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (mut rig, t2) = standard_rig(registry(log.clone(), None));
        define_legacy(&mut rig, steps, "A");
        assert!(
            rig.until(|rig| !rig.events("macro.published").is_empty() || !rig.refused().is_empty()),
            "{label}: a refusal or publication is observed"
        );
        assert!(rig.events("macro.published").is_empty(), "{label}: nothing is published: {:?}", rig.events("macro.published"));
        let refused = rig.refused();
        assert_eq!(refused.len(), 1, "{label}: one explicit refusal: {refused:?}");
        let reason = refused[0].data["reason"].as_str().unwrap_or_default();
        for fragment in fragments {
            assert!(reason.contains(fragment), "{label}: reason `{reason}` should mention `{fragment}`");
        }
        assert_eq!(rig.host.macro_runner().registry().len(), 0, "{label}: no version registered");
        assert!(rig.host.macro_bindings(t2).is_empty(), "{label}: no character bound");
        assert!(rig.device.acts().is_empty(), "{label}: no device action");
        assert!(!log_contains(&log, "program:signal"), "{label}: no signal delivered");
    }
}

fn project(events: &[ObsEvent]) -> Summary {
    let mut projection = Projection::new();
    projection.apply_all(events);
    projection.summary()
}

fn find_event<'a>(events: &'a [ObsEvent], kind: &EventKind, invocation: u64) -> Vec<&'a ObsEvent> {
    events
        .iter()
        .filter(|event| &event.kind == kind && event.data["invocation"].as_u64() == Some(invocation))
        .collect()
}

#[test]
fn macro_step_effect_links_root_parent_invocation_stream_ticket_and_child_round() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, t2) = standard_rig(registry(log.clone(), None));
    rig.device.hold_acts(true);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"signal": {"to": "T3", "payload": {"go": true}}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.device.held() == 1), "click held at the device");
    // A macro is not finished while its accepted effect is still draining.
    for _ in 0..4 {
        rig.step();
    }
    assert!(rig.events("macro.finished").is_empty(), "drain is separate from outcome");
    rig.device.start_acts();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1 && log_contains(&log, "program:signal")),
        "macro settled: refused={:?}",
        rig.refused()
    );
    finish_caller(&mut rig, caller);
    let events = rig.host.bus().snapshot(0);
    let invoked = events
        .iter()
        .find(|event| event.kind == EventKind::Other("macro.invoked".to_owned()))
        .expect("macro.invoked");
    let parent = invoked.round.expect("caller round id");
    let invocation = invoked.data["invocation"].as_u64().expect("invocation id");
    assert_eq!(invoked.data["root_round"], json!(parent));
    assert_eq!(invoked.data["parent_round"], json!(parent));
    let queued = find_event(&events, &EventKind::EffectQueued, invocation);
    let dispatched = find_event(&events, &EventKind::EffectDispatched, invocation);
    let applied = find_event(&events, &EventKind::EffectApplied, invocation);
    assert_eq!((queued.len(), dispatched.len(), applied.len()), (1, 1, 1), "one full lifecycle for the macro click");
    let (queued, dispatched, applied) = (queued[0], dispatched[0], applied[0]);
    let stream = queued.data["stream"].clone();
    assert_eq!(stream.as_array().map(|parts| parts.len()), Some(2), "stream identity is recorded: {stream}");
    let step_ticket = queued.data["step_ticket"].as_u64().expect("runner step ticket");
    let device_ticket = dispatched.data["ticket"].as_u64().expect("device ticket at dispatch");
    assert_eq!(applied.data["ticket"].as_u64(), Some(device_ticket), "the applied receipt joins the dispatched device ticket");
    assert_ne!(device_ticket, 0);
    for event in [queued, dispatched, applied] {
        assert_eq!(event.round, None, "the macro effect keeps its own stream, not a fake round");
        assert_eq!(event.trigger, Some(t2), "trigger still names the calling Trigger");
        assert_eq!(event.data["origin"], "macro_step");
        assert_eq!(event.data["root_round"], json!(parent));
        assert_eq!(event.data["parent_round"], json!(parent));
        assert_eq!(event.data["invocation"], json!(invocation));
        assert_eq!(event.data["step"], "s0");
        assert_eq!(event.data["effect_id"], 1);
        assert_eq!(event.data["step_ticket"], json!(step_ticket));
        assert_eq!(event.data["stream"], stream);
    }
    assert_eq!(queued.at_us <= dispatched.at_us && dispatched.at_us <= applied.at_us, true);
    assert!(queued.seq < dispatched.seq && dispatched.seq < applied.seq);
    // The signal child round carries the same chain and names the macro step.
    let finished = events
        .iter()
        .find(|event| event.kind == EventKind::Other("macro.finished".to_owned()))
        .expect("macro.finished");
    assert_eq!(finished.round, Some(parent));
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "own macro authority totals applied once");
    assert_eq!(finished.data["root_round"], json!(parent));
    assert_eq!(finished.data["parent_round"], json!(parent));
    assert_eq!(finished.data["drained"], true);
    let started_us = finished.data["started_us"].as_u64().expect("macro start");
    let outcome_us = finished.data["outcome_us"].as_u64().expect("outcome instant");
    let device_end_us = finished.data["device_end_us"].as_u64().expect("device end instant");
    let finished_us = finished.data["finished_us"].as_u64().expect("drain/emit instant");
    assert!(started_us <= outcome_us && outcome_us <= finished_us, "outcome is not the drain time");
    assert!(device_end_us <= finished_us, "device end is recorded separately from finish");
    assert_eq!(finished_us, finished.at_us);
    assert!(applied.seq < finished.seq, "macro finish waits for the effect terminal");
    let steps = finished.data["steps"].as_array().expect("step records");
    let s0 = steps.iter().find(|step| step["id"] == "s0").expect("s0 record");
    assert!(s0["status"].as_str().unwrap_or_default().starts_with("Done"), "{s0}");
    assert_eq!(s0["stream"], stream);
    assert_eq!(s0["step_ticket"], json!(step_ticket));
    let s1 = steps.iter().find(|step| step["id"] == "s1").expect("s1 record");
    assert!(s1["status"].as_str().unwrap_or_default().starts_with("Done"), "{s1}");
    let signal_children = s1["child_rounds"].as_array().expect("signal child round recorded");
    assert_eq!(signal_children.len(), 1, "{s1}");
    let signal_child = signal_children[0].as_u64().expect("child round id");
    assert_ne!(signal_child, parent);
    // Every macro.step entry carries its own step keys and terminal status.
    let step_events = rig.events("macro.step");
    let finished_s0 = step_events
        .iter()
        .flat_map(|event| event.data["entries"].as_array().cloned().unwrap_or_default())
        .find(|entry| entry["id"] == "s0" && entry["phase"] == "finished")
        .expect("finished s0 entry");
    assert_eq!(finished_s0["stream"], stream);
    assert_eq!(finished_s0["step_ticket"], json!(step_ticket));
    assert!(finished_s0["status"].as_str().unwrap_or_default().starts_with("Done"), "{finished_s0}");
    for event in &step_events {
        assert_eq!(event.data["root_round"], json!(parent));
        assert_eq!(event.data["parent_round"], json!(parent));
        assert_eq!(event.data["invocation"], json!(invocation));
    }
    let child_started = events
        .iter()
        .find(|event| event.kind == EventKind::RoundStarted && event.round == Some(signal_child))
        .expect("signal child round.started");
    assert_eq!(child_started.data["origin"], "macro_step");
    assert_eq!(child_started.data["root_round"], json!(parent));
    assert_eq!(child_started.data["parent_round"], json!(parent));
    assert_eq!(child_started.data["invocation"], json!(invocation));
    assert_eq!(child_started.data["step"], "s1");
    assert_eq!(child_started.data["via"], "signal");
    let child_finished = events
        .iter()
        .find(|event| {
            matches!(event.kind, EventKind::RoundFinished | EventKind::RoundAborted)
                && event.round == Some(signal_child)
        })
        .expect("signal child round end");
    assert_eq!(child_finished.data["parent_round"], json!(parent));
    assert_eq!(child_finished.data["invocation"], json!(invocation));
    assert_eq!(child_finished.data["step"], "s1");
    // Projection: one joined macro effect, counted once on its direct parent.
    let summary = project(&events);
    assert_eq!(summary.counts.effects_without_round, 0, "attributed roundless macro effects are not anonymous");
    assert_eq!(summary.counts.effects_queued, 1);
    assert_eq!(summary.counts.effects_dispatched, 1);
    assert_eq!(summary.counts.effects_applied, 1);
    assert_eq!(summary.counts.actions, 1);
    let view = summary
        .effects
        .iter()
        .find(|effect| effect.invocation == Some(invocation))
        .expect("joined macro effect view");
    assert_eq!(view.key, format!("macro:{invocation}:1:s0"));
    assert_eq!(view.effect_id, Some(1));
    assert_eq!(view.round, None);
    assert_eq!(view.trigger.as_deref(), Some("T2"));
    assert_eq!(view.origin.as_deref(), Some("macro_step"));
    assert!(view.derived);
    assert_eq!(view.root_round, Some(parent));
    assert_eq!(view.parent_round, Some(parent));
    assert_eq!(view.step.as_deref(), Some("s0"));
    assert_eq!(view.step_ticket, Some(step_ticket));
    assert_eq!(view.stream, stream.as_array().map(|parts| parts.iter().map(|p| p.as_u64().unwrap()).collect::<Vec<_>>()));
    assert_eq!(view.ticket, Some(device_ticket));
    assert_eq!(view.status, "applied");
    assert!(view.queued_us.is_some() && view.dispatched_us.is_some() && view.settled_us.is_some());
    let parent_view = summary.rounds.iter().find(|round| round.round == parent).expect("parent round view");
    assert_eq!(parent_view.effects, 1, "derived effects are counted on the direct parent");
    assert_eq!(parent_view.direct_effects, 0);
    assert_eq!(parent_view.derived_effects, 1);
    let child_view = summary.rounds.iter().find(|round| round.round == signal_child).expect("child round view");
    assert_eq!(child_view.parent_round, Some(parent));
    assert_eq!(child_view.root_round, Some(parent));
    assert_eq!(child_view.origin.as_deref(), Some("macro_step"));
    assert_eq!(child_view.invocation, Some(invocation));
    assert_eq!(child_view.step.as_deref(), Some("s1"));
    assert_eq!(child_view.via.as_deref(), Some("signal"));
    // Report: derived effects are separate from the parent round's direct list
    // and stages, grouped once, and never appear as unassigned.
    let report = LatencyReport::from_events(&events);
    assert_eq!(report.effects_without_round, 0);
    assert!(report.unassigned_effects.is_empty(), "{:?}", report.unassigned_effects);
    assert_eq!(report.derived_effects.len(), 1);
    assert_eq!(report.derived_effect_events, 3, "queued, dispatched and applied events");
    let derived = &report.derived_effects[0];
    assert_eq!(derived.invocation, Some(invocation));
    assert_eq!(derived.effect_id, Some(1));
    assert_eq!(derived.root_round, Some(parent));
    assert_eq!(derived.parent_round, Some(parent));
    assert_eq!(derived.step.as_deref(), Some("s0"));
    assert_eq!(derived.origin.as_deref(), Some("macro_step"));
    assert_eq!(derived.status, Some(EffectStatus::Applied));
    assert_eq!(derived.step_ticket, Some(step_ticket));
    assert_eq!(derived.ticket, Some(device_ticket));
    assert_eq!(derived.stream, view.stream);
    assert!(derived.device_commit_us.is_some(), "the macro click's device-commit latency is recovered");
    let parent_report = report.rounds.iter().find(|round| round.round == parent).expect("parent round report");
    assert!(parent_report.effects.is_empty(), "no direct effects on the parent");
    assert_eq!(parent_report.derived_effects.len(), 1);
    assert_eq!(parent_report.derived_effects[0].invocation, Some(invocation));
    assert_eq!(parent_report.stages.device_ack_us, None, "derived device time is not folded into parent stage");
    assert_eq!(report.overall.device_commit.count, 1, "the applied derived effect contributes once overall");
    assert!(parent_report.stages.finished_us.is_some(), "the parent round end stays its own stage");
}

#[test]
fn concurrent_macros_keep_same_local_effect_id_failure_and_late_receipts_apart() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig_with_fires(registry(log, None), 2, 1);
    rig.device.hold_acts(true);
    // Two different device resource classes (hid and virtual): the kernel may
    // keep both macro effects in flight at once without weakening its claim
    // serialization, and both macros still use local effect_id 1.
    let macros = [
        ("A", json!([{"click": {"x": 30, "y": 40}}])),
        ("B", json!([{"virtual_click": {"window": 7, "x": 10, "y": 20}}])),
    ];
    for (index, (code, steps)) in macros.into_iter().enumerate() {
        let defined = rig.events("macro.published").len();
        define_legacy(&mut rig, steps, code);
        assert!(
            rig.until(|rig| rig.events("macro.published").len() == defined + 1),
            "published {code}: {:?}",
            rig.refused()
        );
        assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()), "define round {index} settled: refused={:?}", rig.refused());
    }
    let caller = invoke_symbol(&mut rig, "AB");
    let inflight = rig.until(|rig| {
        rig.device.held() == 2
            && rig.host.bus().snapshot(0).iter().filter(|event| event.kind == EventKind::EffectDispatched).count() == 2
    });
    if !inflight {
        let now_events = rig.host.bus().snapshot(0);
        let invoked_now: Vec<_> = now_events.iter().filter(|event| event.kind == EventKind::Other("macro.invoked".to_owned())).map(|event| event.data.clone()).collect();
        let refused_now: Vec<_> = rig.refused().iter().map(|event| event.data.clone()).collect();
        let kinds: Vec<_> = now_events.iter().filter(|event| matches!(event.kind, EventKind::EffectQueued | EventKind::EffectDispatched | EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain) || event.kind == EventKind::Other("macro.finished".to_owned())).map(|event| (event.kind.as_str().to_owned(), event.data.clone())).collect();
        panic!("two macro effects not concurrently held: held={} invoked={invoked_now:?} refused={refused_now:?} kinds={kinds:?}", rig.device.held());
    }
    let mut events = rig.host.bus().snapshot(0);
    let invoked: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("macro.invoked".to_owned()))
        .collect();
    assert_eq!(invoked.len(), 2, "two separate invocations from one Symbols delta");
    let inv_a = invoked.iter().find(|event| event.data["id"] == "T2.A").expect("A invoked").data["invocation"].as_u64().unwrap();
    let inv_b = invoked.iter().find(|event| event.data["id"] == "T2.B").expect("B invoked").data["invocation"].as_u64().unwrap();
    assert_ne!(inv_a, inv_b);
    let mut ids = vec![inv_a, inv_b];
    ids.sort_unstable();
    let parent = invoked[0].round.expect("caller round id");
    assert!(invoked.iter().all(|event| event.round == Some(parent) && event.data["root_round"] == json!(parent) && event.data["parent_round"] == json!(parent)));
    let mut tickets = std::collections::HashMap::new();
    let mut streams = std::collections::HashMap::new();
    let mut ops = std::collections::HashMap::new();
    for &inv in &ids {
        let queued = find_event(&events, &EventKind::EffectQueued, inv);
        let dispatched = find_event(&events, &EventKind::EffectDispatched, inv);
        assert_eq!((queued.len(), dispatched.len()), (1, 1), "invocation {inv} queued and dispatched once");
        assert_eq!(queued[0].data["effect_id"], 1, "every invocation uses local effect_id 1");
        assert_eq!(queued[0].data["step"], "s0");
        assert_eq!(queued[0].data["stream"], dispatched[0].data["stream"]);
        let ticket = dispatched[0].data["ticket"].as_u64().expect("device ticket");
        let stream = queued[0].data["stream"].clone();
        let op = queued[0].data["op"].as_str().expect("op").to_owned();
        assert!(tickets.insert(inv, ticket).is_none(), "no device ticket is shared");
        assert!(streams.insert(inv, stream).is_none(), "no kernel stream is shared");
        ops.insert(inv, op);
        assert_eq!(queued[0].data["step_ticket"], 1, "each invocation-local runner ticket starts at 1");
    }
    assert_eq!(ops[&inv_a], "click");
    assert_eq!(ops[&inv_b], "virtual_click");
    let unique_tickets: std::collections::HashSet<u64> = tickets.values().copied().collect();
    let unique_streams: std::collections::HashSet<Value> = streams.values().cloned().collect();
    assert_eq!(unique_tickets.len(), 2, "concurrent macros have distinct device tickets: {tickets:?}");
    assert_eq!(unique_streams.len(), 2, "concurrent macros have distinct kernel streams: {streams:?}");
    let held = rig.device.held_tickets();
    let ticket_for = |inv: u64| {
        let numeric = tickets[&inv];
        held.iter()
            .copied()
            .find(|ticket| ticket.get() == numeric)
            .expect("held device ticket")
    };
    let finishes = |events: &[ObsEvent], inv: u64| events.iter().find(|event| event.kind == EventKind::Other("macro.finished".to_owned()) && event.data["invocation"] == json!(inv)).cloned();
    // B fails first with a definite rejection while A is still pending.
    assert!(rig.device.answer_held(ticket_for(inv_b), ActScript::rejected("virtual refused")));
    assert!(rig.until(|rig| finishes(&rig.host.bus().snapshot(0), inv_b).is_some()), "B finished first");
    events = rig.host.bus().snapshot(0);
    assert_eq!(finishes(&events, inv_b).unwrap().data["kind"], "failed");
    assert_eq!(finishes(&events, inv_b).unwrap().data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":1,"uncertain":0}), "B's own rejection counted without A");
    assert!(finishes(&events, inv_a).is_none(), "A is still draining after B failed");
    // A's applied receipt arrives late, after its sibling invocation finished.
    assert!(rig.device.answer_held(ticket_for(inv_a), ActScript::applied()));
    assert!(rig.until(|rig| finishes(&rig.host.bus().snapshot(0), inv_a).is_some()), "A finished last");
    finish_caller(&mut rig, caller);
    events = rig.host.bus().snapshot(0);
    assert_eq!(finishes(&events, inv_a).unwrap().data["kind"], "returned");
    assert_eq!(finishes(&events, inv_a).unwrap().data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "A's late applied receipt counted once in its own totals");
    // Each outcome event carries the invocation and its own device ticket.
    for &inv in &ids {
        let outcome = events
            .iter()
            .find(|event| {
                matches!(event.kind, EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain)
                    && event.data["invocation"] == json!(inv)
            })
            .expect("one terminal effect event per invocation");
        assert_eq!(outcome.data["ticket"].as_u64(), Some(tickets[&inv]));
        assert_eq!(outcome.data["stream"], streams[&inv]);
        assert_eq!(outcome.data["effect_id"], 1);
        assert_eq!(outcome.data["step"], "s0");
        assert_eq!(outcome.data["op"], ops[&inv].as_str());
        assert_eq!(outcome.data["origin"], "macro_step");
        assert!(outcome.trigger.is_some());
        if inv == inv_a {
            assert_eq!(outcome.kind, EventKind::EffectApplied);
            assert!(finishes(&events, inv_b).unwrap().seq < outcome.seq, "A's success is a late receipt after B finished");
        } else {
            assert_eq!(outcome.kind, EventKind::EffectRejected);
            assert_eq!(outcome.data["reason"], "virtual refused");
        }
    }
    let summary = project(&events);
    assert_eq!(summary.counts.effects_without_round, 0);
    assert_eq!(summary.counts.effects_queued, 2);
    assert_eq!(summary.counts.effects_dispatched, 2);
    assert_eq!(summary.counts.effects_applied, 1);
    assert_eq!(summary.counts.effects_rejected, 1);
    assert_eq!(summary.counts.actions, 1, "only the applied click counts as an action");
    assert_eq!(summary.effects.len(), 2, "equal local effect ids do not merge concurrent macros");
    let macro_views: Vec<_> = summary.effects.iter().filter(|effect| effect.invocation.is_some()).collect();
    assert_eq!(macro_views.len(), 2);
    for view in &macro_views {
        let inv = view.invocation.unwrap();
        assert_eq!(view.key, format!("macro:{inv}:1:s0"));
        assert_eq!(view.step_ticket, Some(1));
        assert_eq!(view.root_round, Some(parent));
        assert_eq!(view.parent_round, Some(parent));
        assert_eq!(view.step.as_deref(), Some("s0"));
        assert_eq!(view.derived, true);
        assert_eq!(view.ticket, Some(tickets[&inv]));
        assert_eq!(view.op.as_deref(), Some(ops[&inv].as_str()));
        assert_eq!(view.stream, streams[&inv].as_array().map(|parts| parts.iter().map(|p| p.as_u64().unwrap()).collect::<Vec<_>>()));
    }
    let status_of = |inv: u64| macro_views.iter().find(|view| view.invocation == Some(inv)).unwrap().status.as_str();
    assert_eq!(status_of(inv_a), "applied");
    assert_eq!(status_of(inv_b), "rejected");
    let parent_view = summary.rounds.iter().find(|round| round.round == parent).unwrap();
    assert_eq!(parent_view.effects, 2);
    assert_eq!(parent_view.direct_effects, 0);
    assert_eq!(parent_view.derived_effects, 2);
    let report = LatencyReport::from_events(&events);
    assert_eq!(report.effects_without_round, 0);
    assert!(report.unassigned_effects.is_empty());
    assert_eq!(report.derived_effects.len(), 2, "same local effect_id, two derived entries");
    assert_eq!(report.derived_effect_events, 6, "2 queued + 2 dispatched + 2 terminal");
    let mut reported: Vec<u64> = report.derived_effects.iter().map(|effect| effect.invocation.unwrap()).collect();
    reported.sort_unstable();
    assert_eq!(reported, ids);
    assert!(report.derived_effects.iter().all(|effect| effect.effect_id == Some(1)));
    let status = |inv: u64| report.derived_effects.iter().find(|effect| effect.invocation == Some(inv)).unwrap().status;
    assert_eq!(status(inv_a), Some(EffectStatus::Applied));
    assert_eq!(status(inv_b), Some(EffectStatus::Rejected));
    let parent_report = report.rounds.iter().find(|round| round.round == parent).unwrap();
    assert!(parent_report.effects.is_empty());
    assert_eq!(parent_report.derived_effects.len(), 2);
    assert_eq!(parent_report.stages.device_ack_us, None);
    assert_eq!(report.overall.device_commit.count, 1, "one applied effect, its device latency counted once");
}

#[test]
fn sequential_macro_invocations_open_fresh_streams_and_never_merge() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig_with_fires(registry(log, None), 1, 3);
    define_legacy(&mut rig, json!([{"click": {"x": 30, "y": 40}}]), "A");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller1 = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "first invocation finished");
    finish_caller(&mut rig, caller1);
    rig.step();
    let caller2 = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 2), "second invocation finished");
    finish_caller(&mut rig, caller2);
    let events = rig.host.bus().snapshot(0);
    let invoked: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("macro.invoked".to_owned()))
        .collect();
    assert_eq!(invoked.len(), 2, "two sequential invocations");
    let parents: Vec<u64> = invoked.iter().map(|event| event.round.unwrap()).collect();
    assert_ne!(parents[0], parents[1], "a fresh caller round for the second invocation");
    let ids: Vec<u64> = invoked.iter().map(|event| event.data["invocation"].as_u64().unwrap()).collect();
    assert_ne!(ids[0], ids[1], "a fresh invocation id");
    for (position, _inv) in ids.iter().enumerate() {
        assert_eq!(invoked[position].data["root_round"], json!(parents[position]));
        assert_eq!(invoked[position].data["parent_round"], json!(parents[position]));
    }
    let applied: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::EffectApplied)
        .collect();
    assert_eq!(applied.len(), 2);
    assert_ne!(applied[0].data["stream"], applied[1].data["stream"], "the reopened invocation gets a new kernel stream");
    assert_ne!(applied[0].data["ticket"], applied[1].data["ticket"], "the device ticket is fresh too");
    assert_eq!(applied[0].data["effect_id"], applied[1].data["effect_id"], "both start their local effect ids at 1");
    let summary = project(&events);
    assert_eq!(summary.effects.len(), 2, "reopened sequential invocations do not merge");
    assert_eq!(summary.counts.actions, 2);
    assert_eq!(summary.counts.effects_without_round, 0);
    for (position, &inv) in ids.iter().enumerate() {
        let view = summary.effects.iter().find(|view| view.invocation == Some(inv)).expect("invocation view");
        assert_eq!(view.status, "applied");
        assert_eq!(view.root_round, Some(parents[position]));
        assert_eq!(view.parent_round, Some(parents[position]));
        let parent_view = summary.rounds.iter().find(|round| round.round == parents[position]).unwrap();
        assert_eq!(parent_view.effects, 1);
        assert_eq!(parent_view.direct_effects, 0);
        assert_eq!(parent_view.derived_effects, 1);
    }
    let report = LatencyReport::from_events(&events);
    assert!(report.unassigned_effects.is_empty());
    assert_eq!(report.derived_effects.len(), 2);
    for (position, inv) in ids.iter().copied().enumerate() {
        let parent_report = report.rounds.iter().find(|round| round.round == parents[position]).unwrap();
        let _ = inv;
        assert_eq!(parent_report.derived_effects.len(), 1);
        assert_eq!(parent_report.derived_effects[0].invocation, Some(inv));
    }
    assert_eq!(report.overall.device_commit.count, 2);
}

#[test]
fn sequential_effects_in_one_invocation_allocate_monotonic_local_ids_without_reuse() {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    rig.device.hold_acts(true);
    define_legacy(
        &mut rig,
        json!([
            {"click": {"x": 30, "y": 40}},
            {"virtual_click": {"window": 7, "x": 10, "y": 20}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    let mut answered = std::collections::HashSet::new();
    assert!(
        rig.until(|rig| {
            for ticket in rig.device.held_tickets() {
                if answered.insert(ticket.get()) {
                    assert!(rig.device.answer_held(ticket, ActScript::applied()), "held ticket answered");
                }
            }
            rig.events("macro.finished").len() == 1
        }),
        "both sequential effects applied: finished={:?} refused={:?}",
        rig.events("macro.finished").iter().map(|event| event.data.clone()).collect::<Vec<_>>(),
        rig.refused()
    );
    finish_caller(&mut rig, caller);
    let events = rig.host.bus().snapshot(0);
    let invoked = events
        .iter()
        .find(|event| event.kind == EventKind::Other("macro.invoked".to_owned()))
        .expect("macro invoked");
    let invocation = invoked.data["invocation"].as_u64().expect("invocation id");
    let queued: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::EffectQueued && event.data["invocation"] == json!(invocation))
        .collect();
    assert_eq!(queued.len(), 2, "two sequential effect steps queued once each");
    let finished = events.iter().find(|event| event.kind == EventKind::Other("macro.finished".to_owned())).expect("macro finished");
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":2,"dispatched":2,"applied":2,"rejected":0,"uncertain":0}), "both own local ids [1,2] aggregate to two applied effects");
    let ids: Vec<u64> = queued.iter().map(|event| event.data["effect_id"].as_u64().unwrap()).collect();
    assert_eq!(ids, vec![1, 2], "same invocation uses monotonic local ids [1,2] across settled effects");
    let steps: Vec<&str> = queued.iter().map(|event| event.data["step"].as_str().unwrap()).collect();
    assert_eq!(steps, vec!["s0", "s1"]);
    assert_ne!(queued[0].data["stream"], queued[1].data["stream"], "each effect still gets its own kernel stream");
    assert_eq!(queued[0].data["step_ticket"], 1);
    assert_eq!(queued[1].data["step_ticket"], 2);
    let applied: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::EffectApplied && event.data["invocation"] == json!(invocation))
        .collect();
    assert_eq!(applied.len(), 2);
    assert_eq!(applied.iter().map(|event| event.data["effect_id"].as_u64().unwrap()).collect::<Vec<_>>(), vec![1, 2]);
    assert_ne!(applied[0].data["ticket"], applied[1].data["ticket"]);
    let summary = project(&events);
    let views: Vec<_> = summary.effects.iter().filter(|view| view.invocation == Some(invocation)).collect();
    assert_eq!(views.len(), 2, "the two sequential effects stay two views");
    assert_eq!(
        views.iter().map(|view| view.key.clone()).collect::<Vec<_>>(),
        vec![format!("macro:{invocation}:1:s0"), format!("macro:{invocation}:2:s1")]
    );
    assert!(views.iter().all(|view| view.status == "applied" && view.derived && view.parent_round == invoked.round));
    let parent = invoked.round.expect("caller round");
    let parent_view = summary.rounds.iter().find(|round| round.round == parent).unwrap();
    assert_eq!((parent_view.effects, parent_view.direct_effects, parent_view.derived_effects), (2, 0, 2));
    let report = LatencyReport::from_events(&events);
    let derived_ids: Vec<u64> = report.derived_effects.iter().map(|effect| effect.effect_id.unwrap()).collect();
    let mut sorted = derived_ids.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![1, 2], "report keeps both distinct local ids");
    let parent_report = report.rounds.iter().find(|round| round.round == parent).unwrap();
    assert_eq!(parent_report.derived_effects.len(), 2);
    assert!(parent_report.effects.is_empty());
    assert_eq!(report.overall.device_commit.count, 2);
}

#[test]
fn failed_macro_effect_is_not_reused_and_a_retry_is_a_fresh_invocation() {
    let (mut rig, _t2) = standard_rig_with_fires(registry(Arc::new(Mutex::new(Vec::new())), None), 1, 3);
    rig.device.script([ActScript::rejected("first refused"), ActScript::applied()]);
    define_legacy(&mut rig, json!([{"click": {"x": 30, "y": 40}}]), "A");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller1 = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "first invocation finished");
    finish_caller(&mut rig, caller1);
    rig.step();
    let caller2 = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 2), "retry invocation finished");
    finish_caller(&mut rig, caller2);
    let events = rig.host.bus().snapshot(0);
    let invoked: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("macro.invoked".to_owned()))
        .collect();
    assert_eq!(invoked.len(), 2, "first attempt and retry are two invocations");
    let first_inv = invoked[0].data["invocation"].as_u64().unwrap();
    let retry_inv = invoked[1].data["invocation"].as_u64().unwrap();
    assert_ne!(first_inv, retry_inv, "a retry gets a fresh invocation id");
    let finishes: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("macro.finished".to_owned()))
        .collect();
    assert_eq!(finishes.len(), 2);
    assert_eq!(finishes[0].data["kind"], "failed");
    assert_eq!(finishes[0].data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":1,"uncertain":0}), "first attempt rejection not merged with retry");
    assert_eq!(finishes[1].data["kind"], "returned");
    assert_eq!(finishes[1].data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "retry invocation has its own applied total");
    let terminals: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain))
        .collect();
    assert_eq!(terminals.len(), 2, "one terminal per attempt, no replay");
    assert_eq!(terminals[0].data["invocation"], json!(first_inv));
    assert_eq!(terminals[0].data["effect_id"], 1);
    assert_eq!(terminals[1].data["invocation"], json!(retry_inv));
    assert_eq!(terminals[1].data["effect_id"], 1, "new invocation starts its ordinal at 1, never reusing the failed call's key");
    assert_ne!(terminals[0].data["stream"], terminals[1].data["stream"]);
    assert_eq!(rig.device.acts().len(), 2, "one device attempt per invocation; the failed call is not replayed");
    let summary = project(&events);
    assert_eq!(summary.effects.len(), 2, "failed and retried calls never merge");
    let first_view = summary.effects.iter().find(|view| view.invocation == Some(first_inv)).unwrap();
    let retry_view = summary.effects.iter().find(|view| view.invocation == Some(retry_inv)).unwrap();
    assert_eq!(first_view.status, "rejected");
    assert_eq!(retry_view.status, "applied");
    assert_eq!(first_view.key, format!("macro:{first_inv}:1:s0"));
    assert_eq!(retry_view.key, format!("macro:{retry_inv}:1:s0"));
    let report = LatencyReport::from_events(&events);
    assert_eq!(report.derived_effects.len(), 2);
    assert_eq!(report.overall.device_commit.count, 1, "only the retry's applied click is sampled");
}

#[test]
fn macro_program_step_child_round_and_program_effect_stay_on_the_chain() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    define_legacy(
        &mut rig,
        json!([
            {"program": {"program": "41", "function": "scan", "args": [1]}},
            {"signal": {"to": "T3", "payload": {}}, "after": ["s0"]},
            {"click": {"x": 30, "y": 40}, "after": [0]}
        ]),
        "A",
    );
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1 && log_contains(&log, "program:signal")), "macro settled: {:?}", rig.refused());
    finish_caller(&mut rig, caller);
    let events = rig.host.bus().snapshot(0);
    let invoked = events.iter().find(|event| event.kind == EventKind::Other("macro.invoked".to_owned())).unwrap();
    let parent = invoked.round.unwrap();
    let invocation = invoked.data["invocation"].as_u64().unwrap();
    let finished = events.iter().find(|event| event.kind == EventKind::Other("macro.finished".to_owned())).unwrap();
    let steps = finished.data["steps"].as_array().unwrap();
    let program_step = steps.iter().find(|step| step["id"] == "s0").unwrap();
    let program_child = program_step["child_round"].as_u64().expect("program child round id");
    assert_eq!(program_step["child_rounds"], json!([program_child]));
    let signal_step = steps.iter().find(|step| step["id"] == "s1").unwrap();
    let signal_child = signal_step["child_rounds"][0].as_u64().expect("signal child round id");
    let click_step = steps.iter().find(|step| step["id"] == "s2").unwrap();
    let click_stream = click_step["stream"].clone();
    assert_eq!(click_stream.as_array().map(|parts| parts.len()), Some(2));
    let program_started = events
        .iter()
        .find(|event| event.kind == EventKind::RoundStarted && event.round == Some(program_child))
        .expect("program child round.started");
    assert_eq!(program_started.data["origin"], "macro_step");
    assert_eq!(program_started.data["root_round"], json!(parent));
    assert_eq!(program_started.data["parent_round"], json!(parent));
    assert_eq!(program_started.data["invocation"], json!(invocation));
    assert_eq!(program_started.data["step"], "s0");
    assert_eq!(program_started.data["via"], "program");
    assert_eq!(program_started.data["target"], "program");
    let program_finished = events
        .iter()
        .find(|event| matches!(event.kind, EventKind::RoundFinished | EventKind::RoundAborted) && event.round == Some(program_child))
        .expect("program child round end");
    assert_eq!(program_finished.data["parent_round"], json!(parent));
    assert_eq!(program_finished.data["invocation"], json!(invocation));
    assert_eq!(program_finished.data["step"], "s0");
    assert_ne!(program_child, signal_child);
    let signal_started = events
        .iter()
        .find(|event| event.kind == EventKind::RoundStarted && event.round == Some(signal_child))
        .expect("signal child round.started");
    assert_eq!(signal_started.data["via"], "signal");
    assert_eq!(signal_started.data["step"], "s1");
    assert_eq!(signal_started.data["parent_round"], json!(parent));
    // The program step's trace names its child round; the click stream is distinct.
    let step_events = rig.events("macro.step");
    let program_start_entry = step_events
        .iter()
        .flat_map(|event| event.data["entries"].as_array().cloned().unwrap_or_default())
        .find(|entry| entry["id"] == "s0" && entry["phase"] == "started")
        .expect("program started entry");
    assert_eq!(program_start_entry["child_round"], json!(program_child));
    assert!(program_start_entry["stream"].is_null());
    let click_entry = step_events
        .iter()
        .flat_map(|event| event.data["entries"].as_array().cloned().unwrap_or_default())
        .find(|entry| entry["id"] == "s2" && entry["phase"] == "finished")
        .expect("click finished entry");
    assert_eq!(click_entry["stream"], click_stream);
    let summary = project(&events);
    assert_eq!(summary.counts.effects_without_round, 0);
    assert_eq!(summary.counts.actions, 1);
    let parent_view = summary.rounds.iter().find(|round| round.round == parent).unwrap();
    assert_eq!(parent_view.effects, 1);
    assert_eq!(parent_view.direct_effects, 0);
    assert_eq!(parent_view.derived_effects, 1);
    let program_view = summary.rounds.iter().find(|round| round.round == program_child).unwrap();
    assert_eq!(program_view.parent_round, Some(parent));
    assert_eq!(program_view.root_round, Some(parent));
    assert_eq!(program_view.origin.as_deref(), Some("macro_step"));
    assert_eq!(program_view.invocation, Some(invocation));
    assert_eq!(program_view.step.as_deref(), Some("s0"));
    assert_eq!(program_view.via.as_deref(), Some("program"));
    let report = LatencyReport::from_events(&events);
    assert_eq!(report.derived_effects.len(), 1);
    assert_eq!(report.derived_effects[0].parent_round, Some(parent));
    assert_eq!(report.derived_effects[0].step.as_deref(), Some("s2"));
    assert_eq!(report.overall.device_commit.count, 1);
}

#[test]
fn macro_finished_keeps_missing_device_end_empty_for_a_clickless_macro() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log, None));
    define_legacy(&mut rig, json!([{"signal": {"to": "T3", "payload": {}}}]), "A");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "signal-only macro finished");
    finish_caller(&mut rig, caller);
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":0,"dispatched":0,"applied":0,"rejected":0,"uncertain":0}), "clickless macro has an explicit zero own totals object");
    assert!(finished.data["device_end_us"].is_null(), "a clickless macro has no device end: {}", finished.data);
    assert!(finished.data["outcome_us"].is_u64());
    assert!(finished.data["finished_us"].is_u64());
    assert_eq!(finished.data["drained"], true);
    let summary = project(&rig.host.bus().snapshot(0));
    assert_eq!(summary.effects.len(), 0, "no effect was invented for a pure signal macro");
    assert_eq!(summary.counts.actions, 0);
}

#[test]
fn timed_out_macro_keeps_pending_effect_attribution_until_the_late_receipt_drains() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log, None));
    rig.device.hold_acts(true);
    let rich = json!({
        "macro": {
            "id": "late",
            "version": 1,
            "name": "late click",
            "description": "timeout while the click is still at the device",
            "owner": "T1",
            "ring": "supervisor",
            "params": [],
            "returns": "bool",
            "steps": [
                {"id": "s0", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": 30, "y": 40}, "resources": ["hid"], "high_risk": false}},
                {"id": "done", "after": ["s0"], "rights": [], "body": {"kind": "return", "value": true}}
            ],
            "effects": {"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false},
            "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
            "budget": {"max_model_rounds": 0, "max_program_calls": 0, "max_effects": 1, "max_wall_ms": 200, "max_steps": 4},
            "lifetime": {"ttl_ms": 600000, "max_invocations": 100},
            "required_rights": ["hid"]
        },
        "bind": {"target": "T2", "code": "A"},
        "grant": ["T2"]
    });
    define_rich(&mut rig, rich);
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty()), "rich published: {:?}", rig.refused());
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.device.held() == 1 && rig.host.bus().snapshot(0).iter().filter(|event| event.kind == EventKind::EffectDispatched).count() == 1), "click held at device");
    // An unstarted click can be withdrawn on timeout. This case needs a
    // running click whose eventual receipt must still be attributed.
    assert!(rig.device.start_held(rig.device.held_tickets()[0]));
    // Advance the injected host clock past the 200 ms macro budget while the
    // device has still not answered. The macro outcome times out before its
    // accepted effect reaches a terminal state.
    for _ in 0..350 {
        rig.step();
    }
    let events = rig.host.bus().snapshot(0);
    let invoked = events.iter().find(|event| event.kind == EventKind::Other("macro.invoked".to_owned())).expect("macro.invoked");
    let parent = invoked.round.unwrap();
    let invocation = invoked.data["invocation"].as_u64().unwrap();
    assert!(rig.events("macro.finished").is_empty(), "the timed-out macro still drains its accepted device effect");
    assert_eq!(find_event(&events, &EventKind::EffectApplied, invocation).len(), 0, "no receipt was invented before the device answered");
    // The late receipt now arrives; it must join invocation 1, bump its
    // device_end_us and only then emit macro.finished.
    rig.device.start_acts();
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "drained macro finished: {:?}", rig.refused());
    finish_caller(&mut rig, caller);
    let events = rig.host.bus().snapshot(0);
    let applied = find_event(&events, &EventKind::EffectApplied, invocation);
    assert_eq!(applied.len(), 1, "the late applied receipt is attributed to the original invocation");
    let applied = applied[0];
    assert_eq!(applied.round, None);
    assert_eq!(applied.data["root_round"], json!(parent));
    assert_eq!(applied.data["parent_round"], json!(parent));
    assert_eq!(applied.data["step"], "s0");
    assert_eq!(applied.data["effect_id"], 1);
    assert_eq!(applied.data["origin"], "macro_step");
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    assert_eq!(finished.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "late applied receipt is counted once despite timed-out outcome");
    let outcome = finished.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains("Timeout"), "the runner outcome stays Timeout: {outcome}");
    let outcome_us = finished.data["outcome_us"].as_u64().expect("outcome instant");
    let device_end_us = finished.data["device_end_us"].as_u64().expect("device end instant");
    let finished_us = finished.data["finished_us"].as_u64().expect("finish instant");
    assert!(outcome_us < device_end_us, "the outcome preceded the late device terminal: {outcome_us} < {device_end_us}");
    assert!(device_end_us <= finished_us, "finish is after the effect drained");
    assert!(applied.seq < finished.seq, "late receipt is recorded before macro.finished");
    assert_eq!(finished.data["drained"], true);
    let summary = project(&events);
    assert_eq!(summary.counts.effects_without_round, 0);
    assert_eq!(summary.counts.effects_applied, 1, "late applied receipt counted once");
    assert_eq!(summary.counts.actions, 1);
    let view = summary.effects.iter().find(|effect| effect.invocation == Some(invocation)).expect("late effect joined by attribution");
    assert_eq!(view.status, "applied");
    assert_eq!(view.round, None);
    assert_eq!(view.root_round, Some(parent));
    assert_eq!(view.parent_round, Some(parent));
    assert_eq!(view.derived, true);
    assert!(view.settled_us.is_some());
    let parent_view = summary.rounds.iter().find(|round| round.round == parent).unwrap();
    assert_eq!(parent_view.effects, 1);
    assert_eq!(parent_view.direct_effects, 0);
    assert_eq!(parent_view.derived_effects, 1);
    let report = LatencyReport::from_events(&events);
    assert!(report.unassigned_effects.is_empty());
    assert_eq!(report.derived_effects.len(), 1);
    assert_eq!(report.derived_effects[0].status, Some(EffectStatus::Applied));
    assert!(report.derived_effects[0].device_commit_us.is_some());
    assert_eq!(report.overall.device_commit.count, 1);
}
// T8 follow-up: macro model steps are pending state on the invocation, not a
// blocking receive on the host driver. The old ignored probe asserted the
// opposite (one Host::step blocked past the whole 500 ms budget); it is now a
// normal test with the non-blocking assertions.
#[test]
fn idle_macro_stream_waits_for_events_or_its_deadline() {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 500);
    let _caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.requests().len() == 3));
    let deadline = rig.events("macro.model.request")[0].data["deadline_us"].as_u64().unwrap();
    let sink = rig.transport.sink(2);
    rig.step();
    assert_eq!(rig.host.next_wake_us(), Some(deadline), "quiet stream should sleep");
    assert!(sink.send(TransportEvent::ReasoningDelta("r".to_owned())));
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1));
    rig.step();
    assert_eq!(rig.host.next_wake_us(), Some(deadline), "queue drained");

    // More than one Host pass can drain. No later sender wake is
    // needed to resume the remaining events.
    for _ in 0..4096 {
        assert!(sink.send(TransportEvent::ReasoningDelta(String::new())));
    }
    let backlog = sink.backlog();
    rig.step();
    assert!(backlog.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1));
    assert!(rig.until(|_| backlog.load(std::sync::atomic::Ordering::SeqCst) == 0));
    assert_eq!(rig.host.next_wake_us(), Some(deadline));
    assert!(sink.send(done()));
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1));
    assert!(rig.until(|rig| !rig.events("macro.finished").is_empty()));
    assert!(rig.now < deadline);
}

#[test]
fn macro_model_step_is_nonblocking_and_times_out_at_its_absolute_deadline() {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 500);
    let caller = invoke_symbol(&mut rig, "A");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "macro model request started: {:?}",
        rig.refused()
    );
    let started = rig.events("macro.invoked")[0].data["started_us"]
        .as_u64()
        .expect("macro started_us");
    let deadline = started + 500_000;
    let requests = rig.events("macro.model.request");
    assert_eq!(requests[0].data["wall_us"], json!(500_000));
    assert_eq!(requests[0].data["deadline_us"], json!(deadline));
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    assert!(!token.is_cancelled(), "a stream inside its budget is not cancelled");
    let mut next_delta = started + 100_000;
    let mut longest = Duration::ZERO;
    let mut steps = 0u32;
    while rig.now < deadline {
        if rig.now >= next_delta {
            assert!(sink.send(TransportEvent::TextDelta("x".to_owned())));
            assert!(
                sink.send(TransportEvent::TextDelta(String::new())),
                "an empty delta is still a transport event"
            );
            let _ = sink.send(TransportEvent::ReasoningDelta("r".to_owned()));
            next_delta += 100_000;
        }
        // Queue a completion just before the absolute deadline: it must not
        // turn the macro into a success at or after max_wall_ms.
        if rig.now + MS >= deadline {
            assert!(sink.send(TransportEvent::TextDelta("late".to_owned())));
            assert!(sink.send(done()));
        }
        let one = Instant::now();
        rig.step();
        let took = one.elapsed();
        longest = longest.max(took);
        steps += 1;
        if rig.now < deadline {
            assert!(
                rig.events("macro.finished").is_empty(),
                "the macro cannot settle before its absolute deadline"
            );
            assert!(!token.is_cancelled(), "no timeout before the deadline");
        }
        assert!(
            took < Duration::from_millis(250),
            "one Host::step blocked for {:?} while the macro had 500 ms of budget",
            took
        );
    }
    assert!(steps >= 5);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "exactly one completion: {finished:?}");
    let finished = &finished[0];
    assert_eq!(
        finished.data["kind"], "failed",
        "the stream stayed open past max_wall_ms: {}",
        finished.data
    );
    assert!(
        finished.data["outcome"].as_str().unwrap_or_default().contains("Timeout"),
        "{}",
        finished.data
    );
    assert_eq!(
        finished.data["outcome_us"],
        json!(deadline),
        "absolute deadline = invocation start + max_wall_ms, never reset by deltas"
    );
    assert_eq!(finished.data["finished_us"], json!(deadline));
    assert_eq!(finished.data["drained"], true);
    assert!(token.is_cancelled(), "the deadline cancels the transport token");
    assert!(
        finished.data["steps"].to_string().contains("Cancelled"),
        "the running model step is cancelled: {}",
        finished.data
    );
    assert_eq!(rig.host.macro_model_requests(), 1);
    assert_eq!(rig.requests().len(), 3, "one macro request, no retry");
    // Late events from the abandoned stream stay invisible.
    let _ = sink.send(TransportEvent::TextDelta("later".to_owned()));
    let _ = sink.send(done());
    rig.step();
    rig.step();
    assert_eq!(
        rig.events("macro.finished").len(),
        1,
        "late events do not revive or duplicate the macro"
    );
    assert_eq!(rig.requests().len(), 3);
    eprintln!(
        "MACRO MODEL ASYNC budget_ms=500 steps={} longest_step_ms={} outcome=Timeout",
        steps,
        longest.as_millis()
    );
    finish_caller(&mut rig, caller);
    assert_eq!(rig.host.macro_model_requests(), 1);
}

#[test]
fn macro_model_slow_stream_keeps_periodic_trigger_and_host_steps_moving() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig(registry(log.clone(), None));
    define_model_macro(&mut rig, "think", "A", 500);
    let mut timer = program_trigger(42, "receive", false);
    timer.source.kind = SourceKind::Periodic;
    timer.source.signal = None;
    timer.source.first_ms = Some(rig.now / MS + 20);
    timer.source.period_ms = Some(50);
    timer.limits.max_fires = Some(100);
    timer.limits.expires_at_us = Some(3_600_000_000);
    timer.lifecycle.renew_mode = RenewMode::Auto;
    let timer_handle = rig.register(5, Ring::Reactor, timer);
    let before_timer_rounds = rig
        .host
        .bus()
        .snapshot(0)
        .iter()
        .filter(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(timer_handle))
        .count();
    let caller = invoke_symbol(&mut rig, "A");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "macro model request started"
    );
    rig.step();
    let wake = rig.host.next_wake_us().expect("periodic timer remains armed");
    assert!(wake > rig.now && wake <= rig.now + 50 * MS, "timer wake {wake}");
    let started = rig.events("macro.invoked")[0].data["started_us"]
        .as_u64()
        .expect("started_us");
    let sink = rig.transport.sink(2);
    let mut next_delta = rig.now + 30_000;
    let mut longest = Duration::ZERO;
    // Move the host clock 300 ms inside a slow stream with a 500 ms budget,
    // sending only tiny and empty deltas.
    for _ in 0..300 {
        if rig.now >= next_delta {
            let _ = sink.send(TransportEvent::TextDelta(String::new()));
            let _ = sink.send(TransportEvent::TextDelta("x".to_owned()));
            next_delta += 30_000;
        }
        let one = Instant::now();
        rig.step();
        longest = longest.max(one.elapsed());
        assert!(
            rig.events("macro.finished").is_empty(),
            "300 ms into a 500 ms budget the stream is still pending"
        );
    }
    let events = rig.host.bus().snapshot(0);
    let timer_rounds = events
        .iter()
        .filter(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(timer_handle))
        .count();
    assert!(
        timer_rounds >= before_timer_rounds + 3,
        "the parallel periodic Trigger fired while the model stream was pending: before={before_timer_rounds} after={timer_rounds}"
    );
    let timer_finished = events
        .iter()
        .filter(|event| event.kind == EventKind::RoundFinished && event.trigger == Some(timer_handle))
        .count();
    assert!(
        timer_finished > 0,
        "a timer round also completed while the macro model stream is pending"
    );
    assert!(rig.now < started + 500_000, "still inside the macro wall budget");
    assert!(
        longest < Duration::from_millis(250),
        "each host step stayed far below the budget: {:?}",
        longest
    );
    let expected: String = std::iter::repeat_n("x", 9).collect();
    assert!(sink.send(TransportEvent::TextDelta("timer-ok".to_owned())));
    assert!(sink.send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "macro completed: {:?}",
        rig.refused()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["value"], format!("{}timer-ok", expected));
    assert!(
        finished.data["outcome_us"].as_u64().unwrap() < started + 500_000,
        "completed inside the fixed budget"
    );
    eprintln!(
        "MACRO MODEL ASYNC parallel_timer_rounds={} macro_budget_ms=500 longest_step_ms={}",
        timer_rounds - before_timer_rounds,
        longest.as_millis()
    );
    finish_caller(&mut rig, caller);
}

#[test]
fn another_model_round_runs_and_commits_while_a_macro_model_step_is_pending() {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 5_000);
    let mut other = model_trigger("r3", Protocol::Functions, vec![]);
    other.limits.max_fires = Some(1);
    let other_handle = rig.register(5, Ring::Reactor, other);
    let caller = invoke_symbol(&mut rig, "A");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "the macro model stream is pending"
    );
    // A second model round starts and assembles while the macro stream is
    // still pending on the same host.
    rig.fire("r3");
    assert!(
        rig.until(|rig| rig.requests().len() == 4 && rig.host.llm_rounds().len() == 2),
        "the other model round sent its request: {:?}",
        rig.refused()
    );
    assert!(rig.transport.sink(3).send(TransportEvent::TextDelta("other-ok".to_owned())));
    assert!(rig.transport.sink(3).send(done()));
    assert!(
        rig.until(|rig| rig.host.llm_rounds().len() == 1),
        "the other model round committed while the macro is pending: {:?}",
        rig.refused()
    );
    let events = rig.host.bus().snapshot(0);
    let other_commit = events
        .iter()
        .find(|event| event.kind == EventKind::RoundCommitted && event.trigger == Some(other_handle))
        .expect("the other round committed");
    assert!(other_commit.round.is_some());
    assert!(rig.events("macro.finished").is_empty(), "the slow macro is still pending");
    assert_eq!(rig.events("macro.model.request").len(), 1);
    // The macro's own receiver is still the one that settles it.
    assert!(rig.transport.sink(2).send(TransportEvent::TextDelta("macro-ok".to_owned())));
    assert!(rig.transport.sink(2).send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "the macro finishes after the other round: {:?}",
        rig.refused()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["value"], "macro-ok");
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
    finish_caller(&mut rig, caller);
}

#[test]
fn two_concurrent_macros_drain_and_settle_their_model_steps_independently() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig_with_fires(registry(log, None), 2, 1);
    define_model_macro(&mut rig, "alpha", "A", 2_000);
    define_model_macro(&mut rig, "beta", "B", 2_000);
    let caller = invoke_symbol(&mut rig, "AB");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 2 && rig.requests().len() == 5),
        "both macro model requests started: {:?}",
        rig.refused()
    );
    let requests = rig.requests();
    let sink_for = |id: &str| -> usize {
        (3..requests.len())
            .find(|&index| format!("{:?}", requests[index].input).contains(id))
            .expect("the request carries its macro prompt")
    };
    let alpha_sink = sink_for("alpha");
    let beta_sink = sink_for("beta");
    assert_ne!(alpha_sink, beta_sink);
    assert!(!rig.transport.cancel(alpha_sink).is_cancelled());
    assert!(!rig.transport.cancel(beta_sink).is_cancelled());
    assert!(rig
        .transport
        .sink(alpha_sink)
        .send(TransportEvent::TextDelta("al".to_owned())));
    assert!(rig
        .transport
        .sink(alpha_sink)
        .send(TransportEvent::TextDelta(String::new())));
    assert!(rig
        .transport
        .sink(alpha_sink)
        .send(TransportEvent::TextDelta("pha".to_owned())));
    assert!(rig
        .transport
        .sink(alpha_sink)
        .send(done_with_usage(5, 3)));
    rig.step();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "only alpha has a terminal event yet: {finished:?}");
    assert_eq!(finished[0].data["id"], "alpha");
    assert_eq!(finished[0].data["value"], "alpha", "alpha collected only its own deltas");
    assert_eq!(
        finished[0].data["steps"][0]["usage"],
        json!({"input_tokens": 5, "output_tokens": 3}),
        "usage recorded on alpha's model step"
    );
    assert!(rig
        .transport
        .sink(beta_sink)
        .send(TransportEvent::TextDelta("beta-ok".to_owned())));
    assert!(rig
        .transport
        .sink(beta_sink)
        .send(done_with_usage(7, 2)));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 2),
        "both macros finished: {:?}",
        rig.refused()
    );
    let finished = rig.events("macro.finished");
    let alpha = finished.iter().find(|event| event.data["id"] == "alpha").expect("alpha finished");
    let beta = finished.iter().find(|event| event.data["id"] == "beta").expect("beta finished");
    assert_eq!(alpha.data["kind"], "returned", "{}", alpha.data);
    assert_eq!(beta.data["kind"], "returned", "{}", beta.data);
    assert_eq!(beta.data["value"], "beta-ok", "beta collected only its own deltas");
    assert_eq!(alpha.data["counters"]["model_rounds"], 1);
    assert_eq!(beta.data["counters"]["model_rounds"], 1);
    assert_eq!(
        beta.data["steps"][0]["usage"],
        json!({"input_tokens": 7, "output_tokens": 2}),
        "usage recorded on beta's model step"
    );
    let invoked = rig.events("macro.invoked");
    assert_eq!(invoked.len(), 2);
    assert!(alpha.data["invocation"] != beta.data["invocation"]);
    for event in finished.iter().take(2) {
        let invocation = event.data["invocation"].as_u64().unwrap();
        assert!(
            invoked.iter().any(|i| i.data["invocation"] == json!(invocation)),
            "each finish joins its own invocation"
        );
    }
    assert_eq!(rig.host.macro_model_requests(), 2);
    assert_eq!(rig.requests().len(), 5, "one request per macro model step");
    assert!(rig
        .events("macro.model.request")
        .iter()
        .all(|event| event.data["deadline_us"].is_u64()));
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
    finish_caller(&mut rig, caller);
}

#[test]
fn macro_model_slow_stream_leaves_a_sibling_effect_receipt_moving() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (mut rig, _t2) = standard_rig_with_fires(registry(log, None), 2, 1);
    rig.device.hold_acts(true);
    define_model_macro(&mut rig, "think", "A", 2_000);
    define_legacy(&mut rig, json!([{"click": {"x": 30, "y": 40}}]), "B");
    assert!(
        rig.until(|rig| rig.events("macro.published").len() == 2 && rig.host.llm_rounds().is_empty()),
        "both macros published: {:?}",
        rig.refused()
    );
    let caller = invoke_symbol(&mut rig, "AB");
    assert!(
        rig.until(|rig| rig.device.held() == 1 && rig.events("macro.model.request").len() == 1),
        "the click is held and the sibling model stream is pending"
    );
    assert_eq!(rig.requests().len(), 4, "two defines, caller, macro model request");
    assert!(rig.events("macro.finished").is_empty());
    rig.device.start_acts();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "the click macro settled its receipt: {:?}",
        rig.refused()
    );
    assert_eq!(
        rig.events("macro.finished")[0].data["id"],
        "T2.B",
        "the effect macro finished while the model macro is still pending"
    );
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert!(rig.events("macro.finished").iter().all(|event| event.data["id"] != "think"));
    assert_eq!(rig.device.acts().len(), 1);
    assert!(rig.transport.sink(3).send(TransportEvent::TextDelta("device-ok".to_owned())));
    assert!(rig.transport.sink(3).send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 2),
        "the model macro then returns"
    );
    let think = rig
        .events("macro.finished")
        .into_iter()
        .find(|event| event.data["id"] == "think")
        .expect("think finished");
    assert_eq!(think.data["value"], "device-ok");
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
    finish_caller(&mut rig, caller);
}

#[test]
fn estop_while_a_macro_model_stream_is_pending_cancels_it_once_and_never_replays() {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 5_000);
    let _caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3));
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    assert!(!token.is_cancelled());
    rig.host.estop("panel");
    assert!(token.is_cancelled(), "estop cancels the pending model transport synchronously");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "estop settles the macro: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    let outcome = finished[0].data["outcome"].as_str().unwrap_or_default();
    assert!(
        outcome.contains("Host") || outcome.contains("CallerCancelled"),
        "estop cancels the invocation: {outcome}"
    );
    assert!(finished[0].data["steps"].to_string().contains("Cancelled"), "{}", finished[0].data);
    assert_eq!(finished[0].data["drained"], true);
    let _ = sink.send(TransportEvent::TextDelta("late".to_owned()));
    let _ = sink.send(done());
    rig.step();
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1, "late events after estop never leak into a second settlement");
    assert_eq!(rig.host.macro_model_requests(), 1);
    assert_eq!(rig.requests().len(), 3);
    assert!(rig.device.acts().is_empty());
}

#[test]
fn revoking_a_macro_grant_cancels_its_pending_model_stream_and_late_events_are_ignored() {
    let (mut rig, t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 5_000);
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3));
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "think", 1)
        .into_iter()
        .next()
        .expect("T2 holds the use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("host revokes the use grant");
    assert!(!token.is_cancelled(), "the runner decides on the next host pass");
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "revocation needs a pass");
    rig.step();
    assert!(token.is_cancelled(), "grant revocation cancels the pending model transport");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "the invocation is cancelled by the pump");
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    assert!(
        finished[0].data["outcome"].as_str().unwrap_or_default().contains("GrantRevoked"),
        "{}",
        finished[0].data
    );
    assert!(finished[0].data["steps"].to_string().contains("Cancelled"), "{}", finished[0].data);
    let _ = sink.send(done());
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1, "a late completion cannot revive a revoked invocation");
    assert_eq!(rig.requests().len(), 3, "no retry was sent");
    assert!(rig.device.acts().is_empty());
    finish_caller(&mut rig, caller);
}

#[test]
fn revoking_the_callers_inference_right_stops_a_pending_macro_model_stream() {
    let (mut rig, t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, "think", "A", 5_000);
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3));
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    assert!(rig.host.kernel_mut().revoke(None, t2, Rights::INFERENCE, |_, _, _| true));
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "withdrawal needs a pass");
    rig.step();
    assert!(token.is_cancelled(), "losing inference cancels the pending model transport");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "the macro fails promptly: {finished:?}");
    assert_eq!(finished[0].data["kind"], "failed", "{}", finished[0].data);
    let steps = finished[0].data["steps"].to_string();
    assert!(steps.contains("no longer holds the rights this step needs"), "{steps}");
    let started = finished[0].data["started_us"].as_u64().unwrap();
    assert!(
        finished[0].data["outcome_us"].as_u64().unwrap() < started + 5_000_000,
        "stopped well before its wall budget"
    );
    let _ = sink.send(done());
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1);
    assert_eq!(rig.requests().len(), 3);
    finish_caller(&mut rig, caller);
}

#[test]
fn withdrawing_high_risk_approval_stops_a_pending_macro_model_stream() {
    let symbols = symbols_config(vec![(STATIC_CLICK, "x", "static click", json!({"click": {"x": 1, "y": 1}}))]);
    let mut rig = Rig::new(symbols, ProgramRegistry::new());
    let mut ring0 = model_trigger("r0", Protocol::Functions, vec![]);
    ring0.limits.max_fires = Some(1);
    let t0 = rig.register(0, Ring::System, ring0);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec![STATIC_CLICK]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), true));
    let steps = json!([
        {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"},
         "body": {"kind": "model", "prompt": "approval", "effort": "low", "tools": [], "inputs": []}},
        {"id": "type", "after": ["ask"], "rights": ["hid"],
         "body": {"kind": "effect", "op": "fill_at", "args": {"x": 10, "y": 20, "text": "typed"}, "resources": ["hid"], "high_risk": true}},
        {"id": "ret", "after": ["type"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let spec = json!({
        "macro": {
            "id": "approved", "version": 1, "name": "approved slow fill", "description": "approval withdrawal test",
            "owner": "T1", "ring": "supervisor", "params": [], "returns": "bool", "steps": steps,
            "effects": {"actions": ["fill_at"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": true},
            "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
            "budget": {"max_model_rounds": 1, "max_program_calls": 0, "max_effects": 1, "max_wall_ms": 5_000, "max_steps": 5},
            "lifetime": {"ttl_ms": 600000, "max_invocations": 100},
            "required_rights": ["inference", "hid"]
        },
        "bind": {"target": "T2", "code": "M"},
        "grant": ["T2"]
    });
    rig.fire("r0");
    assert!(rig.until(|rig| rig.requests().len() == 1 && rig.host.llm_rounds().len() == 1));
    assert!(rig.transport.sink(0).send(args_done("approval-1", "define", spec)));
    assert!(rig.transport.sink(0).send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()),
        "approved high-risk macro published: {:?}",
        rig.refused()
    );
    let caller = invoke_symbol(&mut rig, "M");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "model request started: {:?}",
        rig.refused()
    );
    let token = rig.transport.cancel(2);
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), false));
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "withdrawal needs a pass");
    rig.step();
    assert!(token.is_cancelled(), "approval withdrawal cancels the pending transport");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "approval withdrawal cancels the invocation: {finished:?}");
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    assert!(
        finished[0].data["outcome"].as_str().unwrap_or_default().contains("ApprovalRevoked"),
        "{}",
        finished[0].data
    );
    assert!(finished[0].data["steps"].to_string().contains("Cancelled"), "{}", finished[0].data);
    let _ = rig.transport.sink(2).send(done());
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1);
    assert!(rig.device.acts().is_empty(), "the high-risk effect never ran");
    finish_caller(&mut rig, caller);
}

#[test]
fn macro_model_stream_failure_and_disconnect_settle_failed_macros_once() {
    let (mut rig, _t2) = standard_rig_with_fires(registry(Arc::new(Mutex::new(Vec::new())), None), 2, 2);
    define_model_macro(&mut rig, "flaky", "A", 5_000);
    let caller1 = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3));
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    assert!(sink.send(TransportEvent::TextDelta("part".to_owned())));
    assert!(sink.send(TransportEvent::Failed { error: "upstream boom".to_owned() }));
    rig.step();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "one failed completion: {finished:?}");
    let first = &finished[0];
    assert_eq!(first.data["kind"], "failed", "{}", first.data);
    let steps = first.data["steps"].to_string();
    assert!(steps.contains("the model step failed: upstream boom"), "{steps}");
    assert!(token.is_cancelled(), "a failed stream cancels its transport token");
    let requests = rig.requests().len();
    let _ = sink.send(done());
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1, "no late success after a transport failure");
    assert_eq!(rig.requests().len(), requests, "no retry after a failed stream");
    finish_caller(&mut rig, caller1);

    define_model_macro(&mut rig, "dropper", "B", 5_000);
    let caller2 = invoke_symbol(&mut rig, "B");
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 2 && rig.requests().len() == 6),
        "the second macro model request started"
    );
    let second_sink_index = rig.requests().len() - 1;
    let _ = rig.transport.sink(second_sink_index).send(TransportEvent::TextDelta("half".to_owned()));
    rig.step();
    assert!(rig.host.next_wake_us().is_some_and(|at| at > rig.now + 1));
    rig.transport.drop_sink(second_sink_index);
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "closed with no queued events");
    rig.step();
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 2),
        "a disconnected stream fails the macro: {:?}",
        rig.refused()
    );
    let finished = rig.events("macro.finished");
    let second = finished
        .iter()
        .find(|event| event.data["invocation"] != first.data["invocation"])
        .expect("second macro finished");
    assert_eq!(second.data["kind"], "failed", "{}", second.data);
    assert!(
        second.data["steps"].to_string().contains("closed without a terminal event"),
        "{}",
        second.data
    );
    assert_eq!(rig.host.macro_model_requests(), 2);
    finish_caller(&mut rig, caller2);
}

#[test]
fn macro_model_step_uses_the_shared_admission_ledger_without_a_second_round_lane() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let symbols = symbols_config(vec![(STATIC_CLICK, "x", "static click", json!({"click": {"x": 1, "y": 1}}))]);
    let mut rig = Rig::with_config(symbols, registry(log, None), |config| {
        config.concurrency.admission = Some(AdmissionConfig {
            base_rpm: 2,
            hard_rpm: 2,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        });
    });
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec![STATIC_CLICK]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    let mut third = model_trigger("r3", Protocol::Functions, vec![]);
    third.limits.max_fires = Some(1);
    let third_handle = rig.register(2, Ring::Reactor, third);
    assert_eq!(rig.host.kernel().admission_charges(), (0, 0));
    define_model_macro(&mut rig, "think", "A", 2_000);
    assert_eq!(
        rig.host.kernel().admission_charges(),
        (1, 0),
        "the publishing model round is charged once"
    );
    // Let the publishing round's per-minute start refund so the caller round
    // and its macro sub-request can both be charged inside base_rpm = 2.
    rig.now += 60_000_001;
    rig.step();
    let caller = invoke_symbol(&mut rig, "A");
    assert_eq!(
        rig.host.kernel().admission_charges(),
        (2, 0),
        "the caller model round is charged"
    );
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "the macro model request started: {:?}",
        rig.refused()
    );
    assert_eq!(
        rig.host.kernel().admission_charges(),
        (3, 0),
        "the macro sub-request is charged to the same admission ledger"
    );
    // concurrency = 1: the caller round holds the only round lane. The nested
    // macro request is covered by that round and must not deadlock on it.
    rig.fire("r3");
    rig.step();
    assert_eq!(
        rig.requests().len(),
        3,
        "another model round is still held out by concurrency=1 while the caller lane is occupied"
    );
    assert!(rig.transport.sink(2).send(TransportEvent::TextDelta("ledger".to_owned())));
    assert!(rig.transport.sink(2).send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "macro returned: {:?}",
        rig.refused()
    );
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert_eq!(rig.events("macro.finished")[0].data["value"], "ledger");
    finish_caller(&mut rig, caller);
    assert_eq!(rig.requests().len(), 3, "the refused third round never sent a request");
    assert_eq!(
        rig.host.kernel().admission_charges(),
        (3, 2),
        "three model requests charged; the third round's concurrency refusal and its real release retry refused by the still-spent RPM are both counted"
    );
    let ledger = rig.host.kernel().event_ledger(third_handle).expect("third event ledger");
    assert_eq!((ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending), (1, 0, 0, 0, 1));
    // The RPM pool is still spent for this minute; a fresh r3 event merges the
    // old pending offer into one latest opportunity and is refused by RPM.
    rig.fire("r3");
    rig.step();
    assert_eq!(rig.requests().len(), 3, "the third trigger is still over RPM");
    assert_eq!(rig.host.kernel().admission_charges(), (3, 3), "the fresh event's RPM refusal is counted once");
    let ledger = rig.host.kernel().event_ledger(third_handle).expect("third event ledger");
    assert_eq!((ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending), (2, 0, 1, 0, 1));
    rig.now += 60_000_001;
    rig.step();
    // The retained opportunity starts at the real refund; its max_fires=1 is
    // now exhausted, so the extra fresh fire below is explicitly dropped rather
    // than starting a second round or being silently lost.
    rig.fire("r3");
    assert!(
        rig.until(|rig| rig.requests().len() == 4),
        "the deferred trigger starts after the per-minute refund: charges={:?}",
        rig.host.kernel().admission_charges()
    );
    assert_eq!(rig.host.kernel().admission_charges(), (4, 3));
    let ledger = rig.host.kernel().event_ledger(third_handle).expect("third event ledger");
    assert_eq!((ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending), (3, 1, 1, 1, 0));
    assert!(rig.transport.sink(3).send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()), "third round settles");
}

#[test]
fn macro_model_request_waits_for_shared_rpm_without_blocking_or_failing_early() {
    check_shared_rpm(2);
}

#[test]
fn pending_macro_model_rechecks_a_new_burst_without_charging_for_wake_queries() {
    check_shared_rpm(3);
}

fn check_shared_rpm(hard_rpm: usize) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let symbols = symbols_config(vec![(STATIC_CLICK, "x", "static click", json!({"click": {"x": 1, "y": 1}}))]);
    let mut rig = Rig::with_config(symbols, registry(log, None), |config| {
        config.concurrency.admission = Some(AdmissionConfig {
            base_rpm: 2,
            hard_rpm,
            voice_rpm: 0,
            concurrency: 2,
            voice_slots: 0,
        });
    });
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec![STATIC_CLICK]);
    ring2.limits.max_fires = Some(1);
    let owner = rig.register(1, Ring::Reactor, ring2);
    // Both per-minute starts fit: one publishing round and one caller round.
    define_model_macro(&mut rig, "think", "A", 120_000);
    let caller = invoke_symbol(&mut rig, "A");
    assert_eq!(rig.host.kernel().admission_charges(), (2, 0));
    assert!(
        rig.until(|rig| rig.events("macro.invoked").len() == 1),
        "the macro is invoked: {:?}",
        rig.refused()
    );
    // The macro's model step is ready, but its request has not been sent:
    // both RPM starts of this minute belong to the publish and caller rounds.
    rig.step();
    rig.step();
    assert!(
        rig.events("macro.model.request").is_empty(),
        "no model request leaves without a shared quota start"
    );
    assert_eq!(rig.requests().len(), 2, "only the publish and caller requests were sent");
    assert!(rig.events("macro.finished").is_empty(), "the macro waits in its pending state instead of failing");
    assert_eq!(rig.host.kernel().admission_charges(), (2, 0), "a refused macro lane is not charged and not a Trigger admission denial");
    assert!(rig.transport.cancels.lock().unwrap().len() == 2, "no transport stream opened while quota is spent");
    let refund = rig.host.next_wake_us().expect("the pool has a refund");
    assert!(refund >= NOW + 60_000_000 && refund <= rig.now + 60_000_000, "refund {refund}");
    if hard_rpm > 2 {
        rig.host.kernel_mut().grant_burst(owner, 1, refund).unwrap();
        assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "new burst unblocks the lease");
        assert!(rig.host.kernel_mut().withdraw_burst(owner));
        assert_eq!(rig.host.next_wake_us(), Some(refund));
    }
    assert_eq!(rig.host.kernel().admission_charges(), (2, 0), "scheduling is read-only");
    // The first pool's minute refunds; the next pump admits the pending
    // request on the same ledger without any new trigger event or retry.
    rig.now = refund - MS;
    rig.step();
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3),
        "the pending request starts when the shared RPM refunds: charges={:?} refused={:?}",
        rig.host.kernel().admission_charges(),
        rig.refused()
    );
    assert_eq!(rig.host.kernel().admission_charges(), (3, 0));
    assert!(rig.events("macro.finished").is_empty(), "still inside the 120 s budget");
    assert!(rig.transport.sink(2).send(TransportEvent::TextDelta("after-refund".to_owned())));
    assert!(rig.transport.sink(2).send(done()));
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "the admitted macro completes: {:?}",
        rig.refused()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["value"], "after-refund");
    assert_eq!(finished.data["steps"][0]["step_ticket"], 1);
    finish_caller(&mut rig, caller);
    assert_eq!(rig.requests().len(), 3, "exactly one macro model request was sent");
}

// ---------- Round121 PHASE53: macro child model transport payload bounds ----------
fn start_bounded_model_macro(id: &str) -> (Rig, usize, EventSink, CancelToken) {
    let (mut rig, _t2) = standard_rig(registry(Arc::new(Mutex::new(Vec::new())), None));
    define_model_macro(&mut rig, id, "A", 30_000);
    let caller = invoke_symbol(&mut rig, "A");
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == 1 && rig.requests().len() == 3), "macro model request started: {:?}", rig.refused());
    let sink = rig.transport.sink(2);
    let token = rig.transport.cancel(2);
    (rig, caller, sink, token)
}

fn assert_bounded_macro_failed(rig: &mut Rig, caller: usize, sink: &EventSink, token: &CancelToken, detail: &str) {
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "wake for queued over-bound events must not be lost");
    let one = Instant::now();
    rig.step();
    assert!(one.elapsed() < Duration::from_millis(500), "over-bound drain must fail without waiting for more transport events");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "over-bound macro settles: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let failure = &finished[0];
    assert_eq!(failure.data["kind"], "failed", "typed failed outcome, never truncated success: {}", failure.data);
    assert!(failure.data["value"].is_null(), "no partial/oversize text is returned or committed as value: {}", failure.data);
    let steps = failure.data["steps"].to_string();
    assert!(steps.contains(detail), "fixed typed failure detail {detail:?} expected in steps: {steps}");
    assert!(failure.data.to_string().len() < 4096, "failure event uses fixed detail, not echoed huge payload");
    assert!(token.is_cancelled(), "over-bound stream cancels its transport token");
    assert_eq!(rig.host.macro_model_requests(), 1, "one child model request, no retry");
    assert_eq!(rig.requests().len(), 3, "no replacement request after failure");
    let _ = sink.send(done());
    rig.step(); rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1, "late events after receiver disposal cannot revive or duplicate macro");
    finish_caller(rig, caller);
    assert_eq!(rig.requests().len(), 3, "settled failure never retries");
}

#[test]
fn macro_model_payload_bounds_accept_normal_multibyte_event_and_exact_cumulative_text_boundary() {
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-multibyte");
    let prefix_len = MODEL_EVENT_MAX_BYTES as usize - 2;
    let mut boundary = "a".repeat(prefix_len);
    boundary.push('é'); // two UTF-8 bytes: total length exactly MODEL_EVENT_MAX_BYTES
    assert_eq!(boundary.len() as u64, MODEL_EVENT_MAX_BYTES);
    assert!(boundary.is_char_boundary(prefix_len));
    assert!(sink.send(TransportEvent::TextDelta(boundary.clone())));
    assert!(sink.send(done()));
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "normal boundary response settles");
    let success = rig.events("macro.finished");
    let answer = &success[0];
    assert_eq!(answer.data["kind"], "returned", "{}", answer.data);
    let value = answer.data["value"].as_str().expect("returned text");
    assert_eq!(value.len() as u64, MODEL_EVENT_MAX_BYTES, "exactly capped multibyte delta retained, not truncated");
    assert!(value.ends_with('é') && value == boundary, "UTF-8 scalar stays intact at byte boundary");
    assert!(!token.is_cancelled(), "accepted boundary does not cancel stream");
    assert_eq!(rig.events("macro.model.request").len(), 1);
    finish_caller(&mut rig, caller);
    drop(rig);

    // Many text deltas filling exactly the per-call cumulative cap still complete normally.
    let (mut rig, caller, sink, _token) = start_bounded_model_macro("bounds-cumulative-exact");
    let chunk = MODEL_EVENT_MAX_BYTES as usize;
    let count = (MODEL_CALL_PAYLOAD_MAX_BYTES as usize) / chunk;
    assert_eq!(count * chunk, MODEL_CALL_PAYLOAD_MAX_BYTES as usize);
    for _ in 0..count { assert!(sink.send(TransportEvent::TextDelta("b".repeat(chunk)))); }
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "exact cumulative boundary is valid and completes");
    let success = rig.events("macro.finished");
    let answer = &success[0];
    assert_eq!(answer.data["kind"], "returned", "{}", answer.data);
    let value = answer.data["value"].as_str().expect("returned text");
    assert_eq!(value.len() as u64, MODEL_CALL_PAYLOAD_MAX_BYTES, "all accepted deltas retained for exact-boundary success");
    assert!(value.bytes().all(|b| b == b'b'));
    finish_caller(&mut rig, caller);
}

#[test]
fn macro_model_payload_bounds_single_oversize_text_tool_reasoning_and_usage_fail_closed() {
    let over = MODEL_EVENT_MAX_BYTES as usize + 1;
    let per_event = format!("exceeded the per-event payload byte limit ({} bytes)", MODEL_EVENT_MAX_BYTES);
    // TextDelta: previously accepted prefix stays partial and is cleared/never returned.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-oversize-text");
    assert!(sink.send(TransportEvent::TextDelta("PARTIAL-PREFIX-MUST-NOT-COMMIT".to_owned())));
    assert!(sink.send(TransportEvent::TextDelta("x".repeat(over))));
    assert!(sink.send(done()));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &per_event);
    assert_eq!(&rig.events("macro.finished")[0].data["kind"], "failed");
    assert!(!rig.events("macro.finished")[0].data.to_string().contains("PARTIAL-PREFIX"));
    drop(rig);
    // ReasoningDelta is ignored content-wise but is still a payload event subject to the cap.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-oversize-reasoning");
    assert!(sink.send(TransportEvent::ReasoningDelta("r".repeat(over))));
    assert!(sink.send(done()));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &per_event);
    drop(rig);
    // Tool argument strings (call-id/name/arguments collectively) are bounded too.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-oversize-tool-args");
    assert!(sink.send(TransportEvent::FunctionArgsDelta { call_id: "call-1".to_owned(), delta: "t".repeat(over) }));
    assert!(sink.send(TransportEvent::FunctionArgsDone { call_id: "call-1".to_owned(), name: "click".to_owned(), arguments: "t".repeat(over) }));
    assert!(sink.send(done()));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &per_event);
    drop(rig);
    // Terminal Completed usage JSON is bounded before model.usage can retain it.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-oversize-usage");
    assert!(sink.send(TransportEvent::TextDelta("ok-before-oversize-usage".to_owned())));
    assert!(sink.send(TransportEvent::Completed { usage: Some(json!({"opaque": "u".repeat(over)})) }));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &per_event);
    assert_eq!(&rig.events("macro.finished")[0].data["kind"], "failed");
    assert!(!rig.events("macro.finished")[0].data.to_string().contains("ok-before-oversize-usage"));
}

#[test]
fn macro_model_payload_bounds_many_deltas_crossing_cumulative_text_and_tool_limits_fail_closed() {
    let cumulative = format!("exceeded the cumulative payload byte limit ({} bytes)", MODEL_CALL_PAYLOAD_MAX_BYTES);
    let chunk = MODEL_EVENT_MAX_BYTES as usize;
    let count = (MODEL_CALL_PAYLOAD_MAX_BYTES as usize) / chunk;
    // Many TextDelta events individually valid and exactly filling the call cap:
    // the next valid one-byte delta crosses the cumulative bound and fails.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-cross-text");
    for _ in 0..count { assert!(sink.send(TransportEvent::TextDelta("a".repeat(chunk)))); }
    assert_eq!(sink.backlog().load(std::sync::atomic::Ordering::SeqCst) as u64, MODEL_CALL_PAYLOAD_MAX_BYTES / MODEL_EVENT_MAX_BYTES);
    assert!(sink.send(TransportEvent::TextDelta("Z".to_owned())));
    assert!(sink.send(done()));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &cumulative);
    drop(rig);
    // Many ignored tool-argument deltas are still accounted against the same
    // per-child-call cumulative payload bound; crossing fails closed.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("bounds-cross-tool-args");
    let tool_chunk = 256 * 1024usize;
    let events = (MODEL_CALL_PAYLOAD_MAX_BYTES as usize / tool_chunk) + 2;
    for _ in 0..events { assert!(sink.send(TransportEvent::FunctionArgsDelta { call_id: "c".to_owned(), delta: "t".repeat(tool_chunk) })); }
    assert!(sink.send(TransportEvent::FunctionArgsDone { call_id: "c".to_owned(), name: "click".to_owned(), arguments: "{}".to_owned() }));
    assert!(sink.send(done()));
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &cumulative);
}

// ---------- Round123 PHASE123: Host-wide accepted payload budget across concurrent macro model calls ----------
fn start_global_model_macros(defs: &[(&str, &str)]) -> (Rig, usize, Vec<(usize, EventSink, CancelToken)>) {
    // One Ring2 caller round invokes every bound macro code at once. Keep the
    // Symbols trigger Explicit/single-fire; all later accounting reuse happens
    // inside that same live caller round, not through a second trigger fire.
    let (mut rig, _t2) = standard_rig_with_fires(registry(Arc::new(Mutex::new(Vec::new())), None), defs.len() as u32, 1);
    for (id, code) in defs { define_model_macro(&mut rig, id, code, 30_000); }
    let codes: String = defs.iter().map(|(_, code)| *code).collect();
    let caller = invoke_symbol(&mut rig, &codes);
    let expected_requests = 1 + 2 * defs.len();
    assert!(rig.until(|rig| rig.events("macro.model.request").len() == defs.len() && rig.requests().len() == expected_requests), "all concurrent macro model requests started: {:?}", rig.refused());
    let requests = rig.requests(); let first_model_request = defs.len() + 1;
    let streams = defs.iter().map(|(id, _)| {
        let index = (first_model_request..requests.len()).find(|&index| format!("{:?}", requests[index].input).contains(id)).expect("macro model request carries its prompt id");
        (index, rig.transport.sink(index), rig.transport.cancel(index))
    }).collect();
    (rig, caller, streams)
}

fn send_full_text_deltas(sink: &EventSink, byte: &str, count: usize) {
    for _ in 0..count { assert!(sink.send(TransportEvent::TextDelta(byte.repeat(MODEL_EVENT_MAX_BYTES as usize)))); }
}

#[test]
fn macro_model_global_payload_budget_two_peers_crossing_rejects_only_offender_and_peer_completes() {
    assert!(MODEL_GLOBAL_PAYLOAD_MAX_BYTES < 2 * MODEL_CALL_PAYLOAD_MAX_BYTES, "global pool is smaller than two full per-call caps, so two individually valid calls really contend");
    assert_eq!(MODEL_GLOBAL_PAYLOAD_MAX_BYTES, 12 * 1024 * 1024);
    let (mut rig, caller, streams) = start_global_model_macros(&[("alpha", "A"), ("beta", "B")]);
    let (alpha_sink, alpha_token) = (&streams[0].1, &streams[0].2); let (beta_sink, beta_token) = (&streams[1].1, &streams[1].2);
    // Each call stays below its own 8MiB per-call cap: alpha would accept 6MiB,
    // beta has 7MiB queued; sum 13MiB > shared 12MiB. No terminal yet so both
    // reservations coexist across this nonblocking pass.
    send_full_text_deltas(alpha_sink, "a", 6);
    send_full_text_deltas(beta_sink, "b", 7);
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1), "queued events wake the host without waiting");
    rig.step();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "only the call crossing the shared budget fails in this pass: {finished:?}");
    let offender = &finished[0];
    assert_eq!(offender.data["id"], "beta", "poll order alpha then beta: beta requests the 13th MiB and is the offender");
    assert_eq!(offender.data["kind"], "failed", "global budget rejection is typed failed, not success: {}", offender.data);
    assert!(offender.data["value"].is_null(), "offending call returns no partial 6MiB prefix: {}", offender.data);
    let fixed = format!("the model step response exceeded the host-wide macro model payload budget ({} bytes)", MODEL_GLOBAL_PAYLOAD_MAX_BYTES);
    let steps = offender.data["steps"].to_string(); assert!(steps.contains(&fixed), "fixed global-budget detail in failed step: {steps}");
    assert!(offender.data.to_string().len() < 4096, "failure event carries fixed reason, not 6MiB/13MiB payload");
    assert!(beta_token.is_cancelled(), "offender stream is cancelled/disposed");
    assert!(!alpha_token.is_cancelled(), "peer inside its own reservation/budget is not cancelled");
    assert_eq!(rig.events("macro.finished").len(), 1, "peer remains pending, not failed or force-completed");
    assert_eq!(rig.host.macro_model_requests(), 2); assert_eq!(rig.requests().len(), 5, "no retry/replacement request");
    // The peer was not starved by beta's failure: its accepted 6MiB reservation
    // is intact and its own terminal completes normally.
    assert!(alpha_sink.send(done()));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 2), "alpha completes after beta failed: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let alpha = finished.iter().find(|event| event.data["id"] == "alpha").expect("alpha finished");
    assert_eq!(alpha.data["kind"], "returned", "{}", alpha.data);
    let value = alpha.data["value"].as_str().expect("alpha text result");
    assert_eq!(value.len() as u64, 6 * MODEL_EVENT_MAX_BYTES, "peer's entire accepted 6MiB prefix is returned intact");
    assert!(value.bytes().all(|b| b == b'a'));
    assert!(!alpha_token.is_cancelled());
    let _ = beta_sink.send(done()); rig.step(); rig.step(); assert_eq!(rig.events("macro.finished").len(), 2, "late beta terminal cannot revive rejected call");
    finish_caller(&mut rig, caller);
    assert_eq!(rig.requests().len(), 5, "rejected offender never retried");
}

#[test]
fn macro_model_global_payload_budget_exact_boundary_completes_and_finish_releases_the_pool() {
    let (mut rig, caller, streams) = start_global_model_macros(&[("alpha", "A"), ("beta", "B"), ("gamma", "C")]);
    // Two distinct pending calls each 6MiB (<8MiB per-call) exactly fill 12MiB.
    send_full_text_deltas(&streams[0].1, "a", 6);
    send_full_text_deltas(&streams[1].1, "b", 6);
    assert_eq!(rig.host.next_wake_us(), Some(rig.now + 1)); rig.step();
    assert!(rig.events("macro.finished").is_empty(), "no terminal yet: both calls pending at exact shared boundary");
    assert!(!streams[0].2.is_cancelled() && !streams[1].2.is_cancelled());
    // Alpha finishes alone: its success disposes/releases its 6MiB reservation.
    assert!(streams[0].1.send(done())); rig.step();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "only alpha terminal so far: {finished:?}");
    assert_eq!(finished[0].data["id"], "alpha"); assert_eq!(finished[0].data["kind"], "returned");
    assert!(!streams[1].2.is_cancelled(), "beta still pending and unaffected");
    // Third pending call gamma asks for 6MiB. Beta still holds 6MiB: gamma
    // fits exactly only if alpha's completed call released its reservation.
    send_full_text_deltas(&streams[2].1, "g", 6); rig.step();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "gamma accepted exact residual 6MiB and stays pending, not failed: {finished:?}");
    assert!(!streams[2].2.is_cancelled());
    assert!(streams[1].1.send(done())); assert!(streams[2].1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 3), "finish-release peers complete: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let beta = finished.iter().find(|event| event.data["id"] == "beta").unwrap(); let gamma = finished.iter().find(|event| event.data["id"] == "gamma").unwrap();
    assert_eq!(beta.data["kind"], "returned", "{}", beta.data); assert_eq!(gamma.data["kind"], "returned", "{}", gamma.data);
    assert_eq!(beta.data["value"].as_str().unwrap().len() as u64, 6 * MODEL_EVENT_MAX_BYTES); assert_eq!(gamma.data["value"].as_str().unwrap().len() as u64, 6 * MODEL_EVENT_MAX_BYTES);
    assert!(beta.data["value"].as_str().unwrap().bytes().all(|b| b == b'b')); assert!(gamma.data["value"].as_str().unwrap().bytes().all(|b| b == b'g'));
    finish_caller(&mut rig, caller);
}

#[test]
fn macro_model_global_payload_budget_cancel_releases_offender_so_other_pending_calls_progress_without_leak() {
    let (mut rig, caller, streams) = start_global_model_macros(&[("alpha", "A"), ("beta", "B"), ("gamma", "C"), ("delta", "D")]);
    // alpha 5MiB + beta 5MiB = 10MiB reserved; gamma not started delivering yet.
    send_full_text_deltas(&streams[0].1, "a", 5); send_full_text_deltas(&streams[1].1, "b", 5);
    rig.step();
    assert!(rig.events("macro.finished").is_empty(), "alpha/beta hold 10MiB with no terminal yet");
    assert!(!streams[0].2.is_cancelled() && !streams[1].2.is_cancelled() && !streams[2].2.is_cancelled());
    // Cancel alpha's transport stream explicitly. Its 5MiB reservation must be
    // released; before release only 2MiB of shared space remained (10+7>12).
    streams[0].2.cancel(); assert!(streams[0].1.send(TransportEvent::Cancelled));
    // gamma wants 7MiB (<8MiB per-call). It is queued only after alpha's cancel is drained.
    send_full_text_deltas(&streams[2].1, "g", 7);
    rig.step();
    let finished = rig.events("macro.finished");
    let cancelled = finished.iter().find(|event| event.data["id"] == "alpha").expect("cancelled alpha settled");
    assert_ne!(cancelled.data["kind"], "returned", "cancelled stream is never returned as success: {}", cancelled.data);
    assert!(cancelled.data["value"].is_null(), "cancelled call returns no 5MiB partial value: {}", cancelled.data);
    assert!(streams[0].2.is_cancelled());
    assert!(finished.iter().all(|event| event.data["id"] != "gamma"), "gamma has no terminal yet; it holds accepted reservation");
    assert!(rig.until(|rig| rig.host.next_wake_us().is_some()), "host remains schedulable");
    // beta reservation5 + gamma reservation7 = shared exact12; gamma could only
    // accept its full 7MiB because alpha's cancellation released its 5MiB.
    assert!(streams[1].1.send(done())); assert!(streams[2].1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 3), "beta and gamma complete independently: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let beta = finished.iter().find(|event| event.data["id"] == "beta").unwrap(); let gamma = finished.iter().find(|event| event.data["id"] == "gamma").unwrap();
    assert_eq!(beta.data["kind"], "returned", "{}", beta.data); assert_eq!(gamma.data["kind"], "returned", "{}", gamma.data);
    assert_eq!(beta.data["value"].as_str().unwrap().len() as u64, 5 * MODEL_EVENT_MAX_BYTES); assert_eq!(gamma.data["value"].as_str().unwrap().len() as u64, 7 * MODEL_EVENT_MAX_BYTES);
    assert!(beta.data["value"].as_str().unwrap().bytes().all(|b| b == b'b')); assert!(gamma.data["value"].as_str().unwrap().bytes().all(|b| b == b'g'));
    assert!(!streams[1].2.is_cancelled() && !streams[2].2.is_cancelled());
    // beta/gamma successes released their 5+7MiB; alpha was already released
    // by cancellation. The fourth call delta has been pending empty all along.
    // It can now reserve the full 8MiB per-call cap only if none leaked.
    send_full_text_deltas(&streams[3].1, "z", 8);
    assert!(streams[3].1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 4), "pending delta uses fully released pool: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let delta = finished.iter().find(|event| event.data["id"] == "delta").expect("delta finished");
    assert_eq!(delta.data["kind"], "returned", "{}", delta.data);
    let value = delta.data["value"].as_str().expect("delta result"); assert_eq!(value.len() as u64, MODEL_CALL_PAYLOAD_MAX_BYTES); assert!(value.bytes().all(|b| b == b'z'));
    assert!(!streams[3].2.is_cancelled());
    finish_caller(&mut rig, caller);
}

// ---------- Round124 PHASE124: bounded upstream macro EventSink (nonblocking) ----------
#[test]
fn macro_model_event_sink_upstream_bounds_fail_closed_count_byte_and_oversize() {
    let overflow_detail = "the model transport event queue overflowed its bounded upstream capacity";
    // 1. One event above the upstream per-event queue budget is refused by send
    // synchronously (never blocks/waits for the Host), closes the upstream
    // stream, wakes Host, and surfaces as typed failed with no value/retry.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("queue-upstream-oversize");
    assert!(!sink.send(TransportEvent::TextDelta("x".repeat(MODEL_EVENT_QUEUE_MAX_EVENT_BYTES as usize + 1))), "oversize upstream event refused immediately");
    assert!(sink.overflowed().load(std::sync::atomic::Ordering::SeqCst));
    assert!(sink.closed().load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(sink.backlog().load(std::sync::atomic::Ordering::SeqCst), 0, "refused event is not counted as queued");
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, overflow_detail);
    drop(rig);
    // 2. Event-count bound: exactly MODEL_EVENT_QUEUE_CAPACITY zero-payload
    // events accepted (existing 4096-event drain semantics preserved); the next
    // one is refused, upstream closes/wakes, accepted prefix drains then typed
    // upstream overflow failure. No silent successful empty response.
    let (mut rig, caller, sink, token) = start_bounded_model_macro("queue-upstream-count");
    for _ in 0..MODEL_EVENT_QUEUE_CAPACITY { assert!(sink.send(TransportEvent::ReasoningDelta(String::new()))); }
    assert_eq!(sink.queued_bytes().load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(sink.backlog().load(std::sync::atomic::Ordering::SeqCst), MODEL_EVENT_QUEUE_CAPACITY);
    assert!(!sink.send(TransportEvent::ReasoningDelta(String::new())), "queue capacity +1 refused nonblockingly");
    assert!(sink.overflowed().load(std::sync::atomic::Ordering::SeqCst)); assert!(sink.closed().load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(sink.backlog().load(std::sync::atomic::Ordering::SeqCst), MODEL_EVENT_QUEUE_CAPACITY, "refused extra event not counted");
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, overflow_detail);
    drop(rig);
    // 3. Queued payload-byte bound: nine1MiB events accepted exactly up to 9MiB
    // upstream queue budget; the tenth is refused synchronously. Host drains
    // accepted prefix and fails closed (existing per-call8MiB detail wins first)
    // with no partial returned value/token canceled/no retry. queued_bytes
    // decreases as events are received (observed before refusal and drained).
    let (mut rig, caller, sink, token) = start_bounded_model_macro("queue-upstream-bytes");
    let chunk = "b".repeat(MODEL_EVENT_MAX_BYTES as usize);
    for _ in 0..9 { assert!(sink.send(TransportEvent::TextDelta(chunk.clone()))); }
    assert_eq!(sink.queued_bytes().load(std::sync::atomic::Ordering::SeqCst), MODEL_EVENT_QUEUE_MAX_BYTES);
    assert!(!sink.send(TransportEvent::TextDelta(chunk)), "10th MiB refused: queued payload byte budget would be exceeded");
    assert!(sink.overflowed().load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(sink.queued_bytes().load(std::sync::atomic::Ordering::SeqCst), MODEL_EVENT_QUEUE_MAX_BYTES, "refused event does not add queued bytes");
    let cumulative = format!("exceeded the cumulative payload byte limit ({} bytes)", MODEL_CALL_PAYLOAD_MAX_BYTES);
    assert_bounded_macro_failed(&mut rig, caller, &sink, &token, &cumulative);
    assert_eq!(sink.queued_bytes().load(std::sync::atomic::Ordering::SeqCst), 0, "accepted queued payload released on receive/drop");
}

// ---------- Round126 PHASE126: per-Host global accepted payload budget across normal LLM streams ----------
const NORMAL_GLOBAL_CHUNK: usize = 1024 * 1024;
fn normal_budget_rig(channels: &[&str]) -> (Rig, Vec<Handle>) {
    let mut rig = Rig::new(vec![], ProgramRegistry::new()); let mut handles = Vec::new();
    for (slot, channel) in channels.iter().enumerate() {
        let mut config = model_trigger(channel, Protocol::Functions, vec![]);
        config.input.tools.core = false; config.input.tools.tail.clear();
        config.input.blocks[0].text = format!("normal global budget stream {channel}");
        handles.push(rig.register(slot, Ring::Reactor, config));
    }
    (rig, handles)
}
fn start_normal_trigger(rig: &mut Rig, channel: &str, expected_requests: usize, expected_live: usize) -> (EventSink, CancelToken) {
    let index = rig.requests().len();
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: channel.to_owned() }, rig.now), 1, "normal trigger {channel} starts one round");
    assert!(rig.until(|rig| rig.requests().len() == expected_requests && rig.host.llm_rounds().len() == expected_live), "normal request {channel} started: {:?}", rig.refused());
    (rig.transport.sink(index), rig.transport.cancel(index))
}
fn normal_payload_event(rig: &Rig, kind: EventKind) -> Vec<ObsEvent> { rig.host.bus().snapshot(0).into_iter().filter(|event| event.kind == kind).collect() }
fn feed_one_mib_pair(rig: &mut Rig, a: &EventSink, b: &EventSink) {
    for _ in 0..6 {
        assert!(a.send(TransportEvent::TextDelta("a".repeat(NORMAL_GLOBAL_CHUNK))));
        assert!(b.send(TransportEvent::TextDelta("b".repeat(NORMAL_GLOBAL_CHUNK))));
        rig.step(); // one1MiB drain allowance per normal round: exactly one event from each
    }
    assert!(normal_payload_event(rig, EventKind::RoundAborted).is_empty(), "both streams stay within global pool");
    assert!(normal_payload_event(rig, EventKind::RoundCommitted).is_empty(), "no terminal yet: both accepted reservations live");
}
fn normal_global_reason() -> String { format!("the model response exceeded the host-wide normal model accepted payload budget ({} bytes)", NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES) }

#[test]
fn normal_model_global_payload_budget_two_legal_streams_crossing_rejects_only_offender_peer_commits() {
    assert_eq!(NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES, 12 * 1024 * 1024);
    assert!(NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES < 2 * 8 * 1024 * 1024, "two individually-valid <8MiB streams can contend for the shared pool");
    let (mut rig, handles) = normal_budget_rig(&["normal-a", "normal-b"]);
    let (a, a_token) = start_normal_trigger(&mut rig, "normal-a", 1, 1);
    let (b, b_token) = start_normal_trigger(&mut rig, "normal-b", 2, 2);
    feed_one_mib_pair(&mut rig, &a, &b); // a6MiB + b6MiB = exactly12MiB reserved, neither finished
    assert!(b.send(TransportEvent::TextDelta("B".repeat(NORMAL_GLOBAL_CHUNK)))); // b seventh MiB crosses
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1), "b reaches typed global budget abort: {:?}", rig.refused());
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1); assert_eq!(aborted[0].trigger, Some(handles[1]), "only normal-b is aborted");
    assert_eq!(aborted[0].data["reason"], json!(normal_global_reason()), "fixed global-budget reason: {}", aborted[0].data);
    assert!(aborted[0].data.to_string().len() < 4096, "abort does not echo6MiB prefix or seventh MiB payload");
    assert!(b_token.is_cancelled(), "offender stream transport token canceled"); assert!(!a_token.is_cancelled(), "peer token untouched");
    assert!(normal_payload_event(&rig, EventKind::RoundCommitted).is_empty(), "no partial commit of offender6MiB response");
    assert!(normal_payload_event(&rig, EventKind::EffectDispatched).is_empty());
    assert_eq!(rig.requests().len(), 2, "no retry/replacement normal request");
    assert_eq!(normal_payload_event(&rig, EventKind::TriggerFired).len(), 2);
    assert!(a.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 1), "peer a commits normally after b fails: {:?}", rig.refused());
    let committed = normal_payload_event(&rig, EventKind::RoundCommitted); assert_eq!(committed[0].trigger, Some(handles[0]));
    assert_eq!(normal_payload_event(&rig, EventKind::RoundAborted).len(), 1); assert_eq!(rig.requests().len(), 2);
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()), "both normal rounds settle");
}

#[test]
fn normal_model_global_payload_budget_exact_boundary_finish_releases_for_later_stream() {
    let (mut rig, handles) = normal_budget_rig(&["bound-a", "bound-b", "bound-c", "bound-d"]);
    let (a, _at) = start_normal_trigger(&mut rig, "bound-a", 1, 1);
    let (b, _bt) = start_normal_trigger(&mut rig, "bound-b", 2, 2);
    feed_one_mib_pair(&mut rig, &a, &b); // exactly12MiB total boundary, both pending
    assert!(a.send(done())); // success terminal releases a's6MiB, b still pending6
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 1), "a commits on exact boundary");
    assert_eq!(normal_payload_event(&rig, EventKind::RoundCommitted)[0].trigger, Some(handles[0]));
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty()); assert_eq!(rig.host.llm_rounds().len(), 1, "only b still live");
    let (c, _ct) = start_normal_trigger(&mut rig, "bound-c", 3, 2);
    for _ in 0..6 { assert!(c.send(TransportEvent::TextDelta("c".repeat(NORMAL_GLOBAL_CHUNK)))); } assert!(c.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 2), "c uses exactly released6MiB + remaining6 and commits: {:?}", rig.refused());
    let committed = normal_payload_event(&rig, EventKind::RoundCommitted); assert!(committed.iter().any(|e| e.trigger == Some(handles[2])));
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty()); assert_eq!(rig.requests().len(), 3);
    assert!(b.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 3), "b commits");
    let (d, dt) = start_normal_trigger(&mut rig, "bound-d", 4, 1);
    for _ in 0..8 { assert!(d.send(TransportEvent::TextDelta("d".repeat(NORMAL_GLOBAL_CHUNK)))); } assert!(d.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 4), "later d uses full released pool for8MiB accepted text: {:?}", rig.refused());
    assert_eq!(normal_payload_event(&rig, EventKind::RoundCommitted)[3].trigger, Some(handles[3]));
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty()); assert!(!dt.is_cancelled()); assert_eq!(rig.requests().len(), 4);
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
}

#[test]
fn normal_model_global_payload_budget_cancel_releases_offender_and_later_stream_has_full_pool() {
    let (mut rig, handles) = normal_budget_rig(&["cancel-a", "cancel-b", "cancel-c", "retry-d"]);
    let (a, a_token) = start_normal_trigger(&mut rig, "cancel-a", 1, 1);
    let (b, b_token) = start_normal_trigger(&mut rig, "cancel-b", 2, 2);
    feed_one_mib_pair(&mut rig, &a, &b); // ledger12
    a_token.cancel(); assert!(a.send(TransportEvent::Cancelled));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1), "cancelled a aborts promptly");
    assert_eq!(normal_payload_event(&rig, EventKind::RoundAborted)[0].trigger, Some(handles[0]));
    assert!(normal_payload_event(&rig, EventKind::RoundCommitted).is_empty()); assert!(!b_token.is_cancelled()); assert_eq!(normal_payload_event(&rig, EventKind::RoundAborted).len(), 1);
    let (c, _ct) = start_normal_trigger(&mut rig, "cancel-c", 3, 2);
    for _ in 0..6 { assert!(c.send(TransportEvent::TextDelta("e".repeat(NORMAL_GLOBAL_CHUNK)))); } assert!(c.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 1), "c commits using released cancelled reservation: {:?}", rig.refused());
    assert_eq!(normal_payload_event(&rig, EventKind::RoundCommitted)[0].trigger, Some(handles[2]));
    assert!(b.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 2), "b commits");
    assert_eq!(normal_payload_event(&rig, EventKind::RoundAborted).len(), 1);
    let (d, d_token) = start_normal_trigger(&mut rig, "retry-d", 4, 1);
    for _ in 0..8 { assert!(d.send(TransportEvent::TextDelta("f".repeat(NORMAL_GLOBAL_CHUNK)))); } assert!(d.send(done()));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundCommitted).len() == 3), "later d reserves8MiB after cancel/finish release: {:?}", rig.refused());
    assert_eq!(normal_payload_event(&rig, EventKind::RoundCommitted)[2].trigger, Some(handles[3]));
    assert!(!d_token.is_cancelled()); assert_eq!(rig.requests().len(), 4, "no automatic retry of cancelled/aborted streams");
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
}

// ---------- G-Integration-4: per-Host accepted-payload total ledger ----------
const TOTAL_LEDGER_CHUNK: usize = 1024 * 1024;
const TOTAL_LEDGER_MIB: u64 = 1024 * 1024;

fn total_payload_rig(
    total_limit: Option<u64>,
    normal_channels: &[&str],
    macros: &[(&str, &str)],
) -> (Rig, Vec<Handle>, Vec<(EventSink, CancelToken)>, Vec<(EventSink, CancelToken)>) {
    let (mut rig, _t2) = standard_rig_with_fires(
        registry(Arc::new(Mutex::new(Vec::new())), None),
        macros.len().max(1) as u32,
        1,
    );
    if let Some(total_limit) = total_limit {
        assert_eq!(rig.host.accepted_payload_reserved(), 0, "the test budget is installed before any payload");
        rig.host.set_accepted_payload_budget_for_test(HostAcceptedPayloadBudget::with_limits(
            NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
            MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
            total_limit,
        ));
    }
    let mut handles = Vec::new();
    for (offset, channel) in normal_channels.iter().enumerate() {
        let mut config = model_trigger(channel, Protocol::Functions, vec![]);
        config.input.tools.core = false;
        config.input.tools.tail.clear();
        config.input.blocks[0].text = format!("accepted-payload total ledger stream {channel}");
        handles.push(rig.register(5 + offset, Ring::Reactor, config));
    }
    for (id, code) in macros {
        define_model_macro(&mut rig, id, code, 30_000);
    }
    let codes: String = macros.iter().map(|(_, code)| *code).collect();
    let caller = invoke_symbol(&mut rig, &codes);
    let expected_requests = 2 * macros.len() + 1;
    assert!(
        rig.until(|rig| rig.events("macro.model.request").len() == macros.len() && rig.requests().len() == expected_requests),
        "all concurrent macro model requests started: {:?}",
        rig.refused()
    );
    // The caller Symbols round is an ordinary LLM stream too: its code text is
    // a normal accepted payload. End that stream now (the round still waits
    // for its pending macro invocations), so the MiB arithmetic below covers
    // only the streams under test.
    assert!(rig.transport.sink(caller).send(done()), "the caller stream accepts its terminal");
    assert!(
        rig.until(|rig| rig.host.normal_model_payload_reserved() == 0),
        "the caller's accepted-payload reservation was released while its macros stay pending"
    );
    let requests = rig.requests();
    let macro_streams = macros
        .iter()
        .map(|(id, _)| {
            let index = (macros.len() + 1..requests.len())
                .find(|&index| format!("{:?}", requests[index].input).contains(id))
                .expect("the macro model request carries its prompt id");
            (rig.transport.sink(index), rig.transport.cancel(index))
        })
        .collect();
    let mut normal_streams = Vec::new();
    for channel in normal_channels {
        normal_streams.push(start_ledger_normal(&mut rig, channel));
    }
    (rig, handles, macro_streams, normal_streams)
}

fn start_ledger_normal(rig: &mut Rig, channel: &str) -> (EventSink, CancelToken) {
    let index = rig.requests().len();
    assert_eq!(
        rig.host.deliver(Event::ExternalChannel { channel: channel.to_owned() }, rig.now),
        1,
        "normal ledger trigger {channel} starts one round"
    );
    assert!(
        rig.until(|rig| rig.requests().len() == index + 1),
        "normal ledger request {channel} started: {:?}",
        rig.refused()
    );
    (rig.transport.sink(index), rig.transport.cancel(index))
}

fn feed_mib(sink: &EventSink, byte: &str, count: usize) {
    for _ in 0..count {
        assert!(
            sink.send(TransportEvent::TextDelta(byte.repeat(TOTAL_LEDGER_CHUNK))),
            "one MiB accepted event fits the bounded upstream queue"
        );
    }
}

fn feed_ledger_normal(rig: &mut Rig, sink: &EventSink, byte: &str, count: usize) {
    feed_mib(sink, byte, count);
    for _ in 0..count {
        rig.step();
    }
}

fn finish_ledger_callers(rig: &mut Rig) {
    assert!(
        rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()),
        "all model and macro rounds settled; refused={:?}",
        rig.refused()
    );
}

fn assert_ledger(snapshot: &Value, normal: u64, macro_reserved: u64, total_limit: u64) {
    let total = normal + macro_reserved;
    assert_eq!(snapshot["normal"]["reserved"], json!(normal), "normal reserved: {snapshot}");
    assert_eq!(snapshot["macro"]["reserved"], json!(macro_reserved), "macro reserved: {snapshot}");
    assert_eq!(snapshot["total"]["reserved"], json!(total), "total == normal + macro: {snapshot}");
    assert_eq!(snapshot["normal"]["limit"], json!(NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES));
    assert_eq!(snapshot["macro"]["limit"], json!(MODEL_GLOBAL_PAYLOAD_MAX_BYTES));
    assert_eq!(snapshot["total"]["limit"], json!(total_limit));
    assert!(total <= total_limit, "the Host accepted-payload total is never exceeded");
}

#[test]
fn accepted_payload_total_ledger_mixed_normal_macro_exact_24mib_and_pool_precedence() {
    assert_eq!(HOST_ACCEPTED_PAYLOAD_MAX_BYTES, 24 * 1024 * 1024);
    assert_eq!(
        HOST_ACCEPTED_PAYLOAD_MAX_BYTES,
        NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES + MODEL_GLOBAL_PAYLOAD_MAX_BYTES
    );
    let (mut rig, handles, macros, normals) = total_payload_rig(
        None,
        &["ledger-normal-a", "ledger-normal-b"],
        &[("alpha", "A"), ("beta", "B")],
    );
    // Two ordinary rounds accept 6MiB each: exactly the normal pool.
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_ledger_normal(&mut rig, &normals[1].0, "m", 6);
    // Two macro calls accept 6MiB each: exactly the macro pool, total 24MiB.
    feed_mib(&macros[0].0, "a", 6);
    feed_mib(&macros[1].0, "b", 6);
    rig.step();
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty(), "the old legal 24MiB mix is still legal");
    assert!(rig.events("macro.finished").is_empty());
    assert_eq!(rig.host.accepted_payload_reserved(), 24 * TOTAL_LEDGER_MIB);
    assert_ledger(&rig.host.payload_budget_snapshot(), 12 * TOTAL_LEDGER_MIB, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.host.normal_model_payload_reserved(), 12 * TOTAL_LEDGER_MIB);
    assert_eq!(rig.host.macro_model_payload_reserved(), 12 * TOTAL_LEDGER_MIB);

    let requests = rig.requests().len();
    // One more normal byte: the normal pool refuses before the total gate, with
    // the unchanged legacy reason and a typed additive receipt.
    assert!(normals[0].0.send(TransportEvent::TextDelta("z".to_owned())));
    assert!(
        rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1),
        "normal pool refusal aborts the offender: {:?}",
        rig.refused()
    );
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted[0].trigger, Some(handles[0]));
    assert_eq!(aborted[0].data["reason"], json!(normal_global_reason()), "legacy normal reason is byte-identical");
    assert_eq!(
        aborted[0].data["payload_budget"],
        json!({"scope": "normal_pool", "limit_bytes": NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES}),
        "pool-first refusal names the normal pool, not host_total: {}",
        aborted[0].data
    );
    assert!(aborted[0].data.to_string().len() < 4096, "receipt does not echo accepted payload");
    assert!(!aborted[0].data.to_string().contains(&"n".repeat(256)), "no payload bytes in the receipt: {}", aborted[0].data);
    assert!(normals[0].1.is_cancelled(), "offender stream cancelled");
    assert!(!normals[1].1.is_cancelled(), "normal peer is untouched");
    assert_eq!(rig.host.normal_model_payload_reserved(), 6 * TOTAL_LEDGER_MIB, "offender's 6MiB released, refused byte not charged");
    assert_eq!(rig.host.macro_model_payload_reserved(), 12 * TOTAL_LEDGER_MIB);
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // One more macro byte: the macro pool (still full) refuses before the now
    // non-full total gate; legacy detail unchanged, receipt scope macro_pool.
    assert!(macros[0].0.send(TransportEvent::TextDelta("z".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "macro pool refusal fails only alpha: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let offender = &finished[0];
    assert_eq!(offender.data["id"], "alpha");
    assert_eq!(offender.data["kind"], "failed");
    assert!(offender.data["value"].is_null(), "no partial 6MiB value escapes");
    let fixed_macro = format!("the model step response exceeded the host-wide macro model payload budget ({MODEL_GLOBAL_PAYLOAD_MAX_BYTES} bytes)");
    assert!(offender.data["steps"].to_string().contains(&fixed_macro), "legacy macro detail is unchanged: {}", offender.data["steps"]);
    assert_eq!(offender.data["payload_budget"], json!({"scope": "macro_pool", "limit_bytes": MODEL_GLOBAL_PAYLOAD_MAX_BYTES}));
    assert!(offender.data.to_string().len() < 4096, "failure event carries fixed reason, not 6MiB payload");
    assert!(!offender.data.to_string().contains(&"a".repeat(256)), "no macro payload echo");
    assert!(macros[0].1.is_cancelled(), "macro offender token cancelled");
    assert!(!macros[1].1.is_cancelled(), "macro peer keeps its reservation");
    assert_eq!(rig.host.macro_model_payload_reserved(), 6 * TOTAL_LEDGER_MIB);
    assert_eq!(rig.host.normal_model_payload_reserved(), 6 * TOTAL_LEDGER_MIB);
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.requests().len(), requests, "neither pool refusal retried or replaced a request");

    // Peers finish normally; every reservation returns to zero.
    assert!(normals[1].0.send(done()));
    assert!(macros[1].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.requests().len(), requests);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_mixed_finishes_release_and_both_pools_are_reusable() {
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        None,
        &["reuse-normal-a", "reuse-normal-b", "reuse-normal-c"],
        &[("alpha", "A"), ("beta", "B"), ("gamma", "C")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "a", 6);
    feed_ledger_normal(&mut rig, &normals[1].0, "b", 6);
    feed_mib(&macros[0].0, "x", 6);
    feed_mib(&macros[1].0, "y", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 12 * TOTAL_LEDGER_MIB, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // One normal round finishes: only its own 6MiB returns.
    assert!(normals[0].0.send(done()));
    assert!(
        rig.until(|rig| rig.host.normal_model_payload_reserved() == 6 * TOTAL_LEDGER_MIB && rig.host.accepted_payload_reserved() == 18 * TOTAL_LEDGER_MIB),
        "normal finish releases exactly its own 6MiB: {:?}",
        rig.host.payload_budget_snapshot()
    );
    assert!(rig.events("macro.finished").is_empty());
    // One macro call finishes: only its own 6MiB returns.
    assert!(macros[0].0.send(done()));
    assert!(
        rig.until(|rig| rig.host.macro_model_payload_reserved() == 6 * TOTAL_LEDGER_MIB && rig.host.accepted_payload_reserved() == 12 * TOTAL_LEDGER_MIB),
        "macro finish releases exactly its own 6MiB: {:?}",
        rig.host.payload_budget_snapshot()
    );
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    // The second macro finishes too: macro pool empty, normal-b still holds 6.
    assert!(macros[1].0.send(done()));
    assert!(
        rig.until(|rig| rig.host.macro_model_payload_reserved() == 0 && rig.host.accepted_payload_reserved() == 6 * TOTAL_LEDGER_MIB),
        "both finished macro calls released their bytes: {:?}",
        rig.host.payload_budget_snapshot()
    );
    // A third (already invoked, still empty) macro call now accepts the full
    // 8MiB per-call cap: 6MiB normal + 8MiB macro = 14MiB total.
    feed_mib(&macros[2].0, "g", 8);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 8 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.events("macro.finished").len(), 2, "gamma stays pending with its accepted 8MiB");
    assert!(!macros[2].1.is_cancelled());

    // normal-b finishes; a third normal round now accepts 8MiB alongside gamma.
    assert!(normals[1].0.send(done()));
    assert!(
        rig.until(|rig| rig.host.normal_model_payload_reserved() == 0 && rig.host.accepted_payload_reserved() == 8 * TOTAL_LEDGER_MIB),
        "normal-b finish releases its 6MiB: {:?}",
        rig.host.payload_budget_snapshot()
    );
    feed_ledger_normal(&mut rig, &normals[2].0, "c", 8);
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 8 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.events("macro.finished").len(), 2);

    // Everything settles: no reservation survives a finished round or call.
    assert!(normals[2].0.send(done()));
    assert!(macros[2].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    assert_eq!(rig.host.normal_model_payload_reserved(), 0);
    assert_eq!(rig.host.macro_model_payload_reserved(), 0);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_mixed_macro_cancel_releases_only_the_cancelled_call() {
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        None,
        &["cancel-normal-a", "cancel-normal-b"],
        &[("alpha", "A"), ("beta", "B"), ("gamma", "C")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_ledger_normal(&mut rig, &normals[1].0, "m", 6);
    feed_mib(&macros[0].0, "a", 6);
    feed_mib(&macros[1].0, "b", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 12 * TOTAL_LEDGER_MIB, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // Cancel alpha mid-flight: its 6MiB returns at disposal; beta and both
    // ordinary streams keep theirs.
    macros[0].1.cancel();
    assert!(macros[0].0.send(TransportEvent::Cancelled));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "cancelled alpha settles: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let cancelled = &finished[0];
    assert_eq!(cancelled.data["id"], "alpha");
    assert_ne!(cancelled.data["kind"], "returned", "cancelled call is never success: {}", cancelled.data);
    assert!(cancelled.data["value"].is_null(), "no partial 6MiB value is returned: {}", cancelled.data);
    assert!(cancelled.data.get("payload_budget").is_none(), "a transport cancel is not a payload-budget refusal");
    assert!(macros[0].1.is_cancelled());
    assert!(!macros[1].1.is_cancelled() && !macros[2].1.is_cancelled());
    assert!(!normals[0].1.is_cancelled() && !normals[1].1.is_cancelled());
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty());
    assert_ledger(&rig.host.payload_budget_snapshot(), 12 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // gamma was empty pending; its 6MiB only fits if the cancelled call really
    // released the macro pool (12MiB reserved again, still exactly 24 total).
    feed_mib(&macros[2].0, "g", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 12 * TOTAL_LEDGER_MIB, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.events("macro.finished").len(), 1, "gamma holds an accepted reservation and stays pending");
    assert!(!macros[2].1.is_cancelled());

    assert!(normals[0].0.send(done()));
    assert!(normals[1].0.send(done()));
    assert!(macros[1].0.send(done()));
    assert!(macros[2].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_host_total_refuses_macro_offender_with_typed_receipt() {
    let total_limit = 13 * TOTAL_LEDGER_MIB;
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        Some(total_limit),
        &["host-total-normal-a"],
        &[("alpha", "A"), ("beta", "B")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_mib(&macros[0].0, "a", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);
    assert!(rig.events("macro.finished").is_empty());

    // 7th MiB on alpha: pool 7 <= 12 and total 13 == T: exact boundary, legal.
    feed_mib(&macros[0].0, "a", 1);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 7 * TOTAL_LEDGER_MIB, total_limit);
    assert!(rig.events("macro.finished").is_empty(), "the exact Host-total boundary is accepted");
    assert!(!macros[0].1.is_cancelled());

    // 8th MiB on alpha: still within its 8MiB per-call cap and the 12MiB macro
    // pool, but 6 + 8 = 14MiB total > 13MiB: only the Host total refuses.
    feed_mib(&macros[0].0, "a", 1);
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "host-total refusal settles alpha: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    let offender = &finished[0];
    assert_eq!(offender.data["id"], "alpha");
    assert_eq!(offender.data["kind"], "failed");
    assert!(offender.data["value"].is_null(), "no 7MiB partial value escapes");
    let fixed = format!("the model step response exceeded the host-wide macro model payload budget ({MODEL_GLOBAL_PAYLOAD_MAX_BYTES} bytes)");
    assert!(offender.data["steps"].to_string().contains(&fixed), "legacy macro detail unchanged: {}", offender.data["steps"]);
    assert_eq!(offender.data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    assert!(offender.data.to_string().len() < 4096, "no 7MiB payload echo");
    assert!(macros[0].1.is_cancelled(), "offender stream cancelled");
    assert!(!macros[1].1.is_cancelled(), "macro peer is untouched");
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty(), "normal peer is untouched");
    assert!(!normals[0].1.is_cancelled());
    // The refused event is not charged and alpha's prior 7MiB is released.
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 0, total_limit);
    assert_eq!(rig.host.accepted_payload_reserved(), 6 * TOTAL_LEDGER_MIB);

    let requests = rig.requests().len();
    // beta (pending empty) can reserve 6MiB: total 12 <= 13, macro 6 <= 12.
    feed_mib(&macros[1].0, "b", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);
    assert_eq!(rig.events("macro.finished").len(), 1, "beta stays pending after its peer's refusal");
    assert!(!macros[1].1.is_cancelled());

    assert!(macros[1].0.send(done()));
    assert!(normals[0].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.requests().len(), requests, "host-total refusal never retries or replaces a request");
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);
}

#[test]
fn accepted_payload_total_ledger_host_total_refuses_normal_round_with_typed_receipt_and_peer_continues() {
    let total_limit = 13 * TOTAL_LEDGER_MIB;
    let (mut rig, handles, macros, normals) = total_payload_rig(
        Some(total_limit),
        &["host-total-normal", "host-total-normal-peer"],
        &[("alpha", "A")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_mib(&macros[0].0, "m", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);

    // The next normal MiB reaches T exactly: still legal, no abort.
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 1);
    assert_ledger(&rig.host.payload_budget_snapshot(), 7 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty());

    // Another normal MiB: normal 8 <= 12 pool, total 14 > 13 -> host_total only.
    assert!(normals[0].0.send(TransportEvent::TextDelta("n".repeat(TOTAL_LEDGER_CHUNK))));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1), "host-total refusal aborts the normal offender: {:?}", rig.refused());
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted[0].trigger, Some(handles[0]));
    assert_eq!(aborted[0].data["reason"], json!(normal_global_reason()), "legacy normal reason stays byte-identical");
    assert_eq!(aborted[0].data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    assert!(aborted[0].data.to_string().len() < 4096, "no accepted payload echo in round.aborted");
    assert!(!aborted[0].data.to_string().contains(&"n".repeat(256)));
    assert!(normals[0].1.is_cancelled());
    assert!(!normals[1].1.is_cancelled(), "normal peer is untouched");
    assert!(!macros[0].1.is_cancelled(), "macro peer is untouched");
    assert!(rig.events("macro.finished").is_empty(), "macro peer holds its reservation and continues");
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 6 * TOTAL_LEDGER_MIB, total_limit);

    let requests = rig.requests().len();
    // A second normal round accepts 6MiB: normal 6 <= 12, total 12 <= 13.
    feed_ledger_normal(&mut rig, &normals[1].0, "p", 6);
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);
    assert_eq!(normal_payload_event(&rig, EventKind::RoundAborted).len(), 1);
    assert!(rig.events("macro.finished").is_empty());

    assert!(normals[1].0.send(done()));
    assert!(macros[0].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.requests().len(), requests, "normal host-total refusal never retries or replaces a request");
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);
}

#[test]
fn accepted_payload_total_ledger_exact_boundary_accepts_zero_bytes_and_never_charges_refused_event() {
    let total_limit = 12 * TOTAL_LEDGER_MIB;
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        Some(total_limit),
        &["boundary-normal"],
        &[("alpha", "A")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_mib(&macros[0].0, "a", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);

    // At the exact total boundary, zero-byte events still pass both pools.
    assert!(normals[0].0.send(TransportEvent::TextDelta(String::new())));
    assert!(macros[0].0.send(TransportEvent::ReasoningDelta(String::new())));
    rig.step();
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty(), "zero-byte normal event never refuses");
    assert!(rig.events("macro.finished").is_empty(), "zero-byte macro event never refuses");
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);

    // One non-zero byte would cross T: the normal round is refused, the event
    // is not charged, its prior 6MiB is released and alpha's remains.
    assert!(normals[0].0.send(TransportEvent::TextDelta("x".to_owned())));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1), "one byte past T refuses: {:?}", rig.refused());
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted[0].data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    assert_eq!(aborted[0].data["reason"], json!(normal_global_reason()));
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 6 * TOTAL_LEDGER_MIB, total_limit);

    assert!(macros[0].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);
}

#[test]
fn accepted_payload_total_ledger_one_step_charges_only_the_first_winner() {
    let total_limit = 13 * TOTAL_LEDGER_MIB;
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        Some(total_limit),
        &["preempt-normal"],
        &[("alpha", "A")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 6);
    feed_mib(&macros[0].0, "a", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 6 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, total_limit);

    // Both sides want the last MiB in the same Host step. `drive` pumps normal
    // rounds before macro invocations; the single ledger serializes the two
    // charges and never splits the remainder.
    feed_mib(&normals[0].0, "n", 1);
    feed_mib(&macros[0].0, "a", 1);
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "the loser of the same-step race fails as host_total: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["id"], "alpha");
    assert_eq!(finished[0].data["kind"], "failed");
    assert!(finished[0].data["value"].is_null());
    assert_eq!(finished[0].data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    let fixed = format!("the model step response exceeded the host-wide macro model payload budget ({MODEL_GLOBAL_PAYLOAD_MAX_BYTES} bytes)");
    assert!(finished[0].data["steps"].to_string().contains(&fixed));
    assert!(normal_payload_event(&rig, EventKind::RoundAborted).is_empty(), "the first charger keeps its accepted MiB");
    assert!(!normals[0].1.is_cancelled());
    // normal-a won the MiB (6+1=7), alpha failed and its prior 6MiB returned.
    assert_ledger(&rig.host.payload_budget_snapshot(), 7 * TOTAL_LEDGER_MIB, 0, total_limit);
    assert!(normals[0].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);
}

#[test]
fn accepted_payload_total_ledger_repeated_cancel_releases_once_and_full_pools_return() {
    let (mut rig, handles, macros, normals) = total_payload_rig(
        None,
        &["repeat-normal-a", "repeat-normal-b"],
        &[("alpha", "A"), ("beta", "B")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 8);
    feed_mib(&macros[0].0, "a", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // Cancel the normal round through the real cancel entry point, twice: the
    // second call finds no round and the reservation cannot be subtracted again.
    let round_id = rig.host.llm_rounds().iter().find(|round| round.source == handles[0]).expect("normal-a model round").id;
    hyperreactor_kernel::host::llm::cancel_round(&mut rig.host, round_id, "repeated cancel first", rig.now);
    hyperreactor_kernel::host::llm::cancel_round(&mut rig.host, round_id, "repeated cancel second", rig.now);
    rig.step();
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "repeated cancel produces one abort: {aborted:?}");
    assert_eq!(aborted[0].trigger, Some(handles[0]));
    assert!(aborted[0].data.get("payload_budget").is_none(), "a caller cancel is not a payload-budget refusal");
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert!(normals[0].1.is_cancelled());
    assert!(!normals[1].1.is_cancelled() && !macros[0].1.is_cancelled() && !macros[1].1.is_cancelled());

    // Cancel alpha on the transport: its 6MiB returns once; beta is untouched.
    macros[0].1.cancel();
    assert!(macros[0].0.send(TransportEvent::Cancelled));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1));
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert!(!macros[1].1.is_cancelled());

    // Both pools are fully reusable: normal 8MiB and macro 8MiB coexist (16MiB).
    feed_ledger_normal(&mut rig, &normals[1].0, "p", 8);
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    feed_mib(&macros[1].0, "b", 8);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 8 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert_eq!(rig.events("macro.finished").len(), 1, "beta stays pending with its new full 8MiB reservation");

    assert!(normals[1].0.send(done()));
    assert!(macros[1].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_timeout_and_estop_release_the_reservations() {
    let (mut rig, _handles, macros, normals) = total_payload_rig(
        None,
        &["release-normal-a"],
        &[("alpha", "A")],
    );
    feed_ledger_normal(&mut rig, &normals[0].0, "n", 8);
    feed_mib(&macros[0].0, "a", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);

    // Advance past the macro model step's absolute 30 s deadline: the failed
    // (timed out) step disposes and returns its 6MiB; the normal round keeps.
    rig.now += 31_000_000;
    rig.step();
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "timed-out alpha settles: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["id"], "alpha");
    assert_eq!(finished[0].data["kind"], "failed");
    assert!(finished[0].data.get("payload_budget").is_none(), "a wall-time timeout is not a payload-budget refusal");
    assert_eq!(rig.host.macro_model_payload_reserved(), 0, "timeout releases the macro reservation");
    assert_eq!(rig.host.normal_model_payload_reserved(), 8 * TOTAL_LEDGER_MIB, "the normal peer keeps its reservation");
    assert_ledger(&rig.host.payload_budget_snapshot(), 8 * TOTAL_LEDGER_MIB, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert!(!normals[0].1.is_cancelled());

    // Emergency stop aborts the remaining ordinary stream and returns its 8MiB.
    rig.host.estop("accepted-payload ledger estop");
    rig.step();
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()), "estop settles every round");
    assert_eq!(rig.host.normal_model_payload_reserved(), 0, "estop releases the normal reservation");
    assert_eq!(rig.host.macro_model_payload_reserved(), 0);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_charges_normal_terminal_usage_and_error_bytes() {
    let total_limit = TOTAL_LEDGER_MIB;
    let (mut rig, handles) = normal_budget_rig(&["terminal-usage", "terminal-error"]);
    rig.host.set_accepted_payload_budget_for_test(HostAcceptedPayloadBudget::with_limits(
        NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        total_limit,
    ));
    let (usage_sink, usage_token) = start_normal_trigger(&mut rig, "terminal-usage", 1, 1);
    feed_ledger_normal(&mut rig, &usage_sink, "u", 1);
    assert_ledger(&rig.host.payload_budget_snapshot(), TOTAL_LEDGER_MIB, 0, total_limit);
    // A Completed event carrying provider usage is payload-bearing and is
    // charged before terminal handling, so at the exact total it is refused.
    assert!(usage_sink.send(TransportEvent::Completed { usage: Some(json!({"input_tokens": 1, "output_tokens": 1})) }));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1), "terminal usage bytes count: {:?}", rig.refused());
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted[0].trigger, Some(handles[0]));
    assert_eq!(aborted[0].data["reason"], json!(normal_global_reason()));
    assert_eq!(aborted[0].data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    assert!(usage_token.is_cancelled());
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);

    // A Failed error string is payload-bearing too; the same boundary refuses it.
    let (error_sink, error_token) = start_normal_trigger(&mut rig, "terminal-error", 2, 1);
    feed_ledger_normal(&mut rig, &error_sink, "e", 1);
    assert_ledger(&rig.host.payload_budget_snapshot(), TOTAL_LEDGER_MIB, 0, total_limit);
    assert!(error_sink.send(TransportEvent::Failed { error: "upstream failed".to_owned() }));
    assert!(rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 2), "terminal error bytes count: {:?}", rig.refused());
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(aborted[1].trigger, Some(handles[1]));
    assert_eq!(aborted[1].data["reason"], json!(normal_global_reason()));
    assert_eq!(aborted[1].data["payload_budget"], json!({"scope": "host_total", "limit_bytes": total_limit}));
    assert!(error_token.is_cancelled());
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, total_limit);
    finish_ledger_callers(&mut rig);
}

#[test]
fn accepted_payload_total_ledger_macro_terminal_usage_is_not_charged_to_the_shared_pool() {
    let (mut rig, _handles, macros, _normals) = total_payload_rig(
        None,
        &[],
        &[("alpha", "A"), ("beta", "B")],
    );
    // Two calls each 6MiB fill the 12MiB macro pool exactly.
    feed_mib(&macros[0].0, "a", 6);
    feed_mib(&macros[1].0, "b", 6);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 12 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    // alpha's terminal usage passes the 1MiB per-event cap but is NOT accumulated
    // into the shared non-terminal pool (existing asymmetry): it completes even
    // though a charged terminal would cross the full 12MiB macro pool.
    let usage = TransportEvent::Completed { usage: Some(json!({"opaque": "u".repeat(1024 * 1024 - 64)})) };
    assert!(macros[0].0.send(usage), "terminal usage fits the 1MiB per-event cap");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "terminal usage is not charged to the shared pool: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["id"], "alpha");
    assert_eq!(finished[0].data["kind"], "returned", "{}", finished[0].data);
    assert_eq!(finished[0].data["value"].as_str().map(str::len), Some(6 * TOTAL_LEDGER_CHUNK));
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 6 * TOTAL_LEDGER_MIB, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    assert!(macros[1].0.send(done()));
    finish_ledger_callers(&mut rig);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
}

#[test]
fn accepted_payload_total_ledger_is_per_host_and_a_fresh_host_starts_at_zero() {
    let (mut rig_a, _handles_a) = normal_budget_rig(&["ledger-host-a"]);
    let (a_sink, a_token) = start_normal_trigger(&mut rig_a, "ledger-host-a", 1, 1);
    for _ in 0..8 {
        assert!(a_sink.send(TransportEvent::TextDelta("a".repeat(NORMAL_GLOBAL_CHUNK))));
        rig_a.step();
    }
    assert_eq!(rig_a.host.accepted_payload_reserved(), 8 * TOTAL_LEDGER_MIB);
    let (mut rig_b, _handles_b) = normal_budget_rig(&["ledger-host-b"]);
    assert_eq!(rig_b.host.accepted_payload_reserved(), 0, "a new Host starts with an empty ledger");
    assert_eq!(rig_b.host.normal_model_payload_reserved(), 0);
    assert_eq!(rig_b.host.macro_model_payload_reserved(), 0);
    assert_ledger(&rig_b.host.payload_budget_snapshot(), 0, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    // B's own 8MiB neither shares nor disturbs A's reservation.
    let (b_sink, _b_token) = start_normal_trigger(&mut rig_b, "ledger-host-b", 1, 1);
    for _ in 0..8 {
        assert!(b_sink.send(TransportEvent::TextDelta("b".repeat(NORMAL_GLOBAL_CHUNK))));
        rig_b.step();
    }
    assert_eq!(rig_b.host.accepted_payload_reserved(), 8 * TOTAL_LEDGER_MIB);
    assert_eq!(rig_a.host.accepted_payload_reserved(), 8 * TOTAL_LEDGER_MIB, "Host A's ledger is independent from Host B");
    assert!(!a_token.is_cancelled());
}

#[test]
fn accepted_payload_budget_test_setter_refuses_to_replace_a_ledger_already_captured_by_a_live_stream() {
    let (mut rig, _handles) = normal_budget_rig(&["setter-guard-a", "setter-guard-b"]);
    let (first, _first_token) = start_normal_trigger(&mut rig, "setter-guard-a", 1, 1);
    // The live normal stream has accepted nothing yet, so the old ledger is
    // idle. It still captured the old ledger `Arc` when its source was built.
    assert_eq!(rig.host.normal_model_payload_reserved(), 0);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    let replacement = HostAcceptedPayloadBudget::with_limits(
        NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        TOTAL_LEDGER_MIB,
    );
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rig.host.set_accepted_payload_budget_for_test(replacement);
    }));
    let panic = refused.expect_err("replacing a ledger captured by a live normal stream must panic");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("model rounds are live") && message.contains("captured the current ledger"),
        "the guard names the captured-ledger precondition: {message}"
    );
    // The refused call changed nothing: the original 24MiB ledger still governs.
    assert_eq!(
        rig.host.payload_budget_snapshot()["total"]["limit"],
        json!(HOST_ACCEPTED_PAYLOAD_MAX_BYTES),
        "the rejected replacement leaves the original ledger intact"
    );
    feed_mib(&first, "s", 1);
    rig.step();
    assert_eq!(
        rig.host.accepted_payload_reserved(),
        TOTAL_LEDGER_MIB,
        "the live stream still charges the original ledger"
    );
    assert_ledger(&rig.host.payload_budget_snapshot(), TOTAL_LEDGER_MIB, 0, HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    // Once the stream has ended and no round exists, replacement is allowed.
    assert!(first.send(done()));
    finish_ledger_callers(&mut rig);
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    let replacement = HostAcceptedPayloadBudget::with_limits(
        NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
        TOTAL_LEDGER_MIB,
    );
    rig.host.set_accepted_payload_budget_for_test(replacement);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, TOTAL_LEDGER_MIB);
    // The next stream is charged by the replacement ledger, whose total is 1MiB.
    let (second, _second_token) = start_normal_trigger(&mut rig, "setter-guard-b", 2, 1);
    feed_mib(&second, "t", 1);
    rig.step();
    assert_ledger(&rig.host.payload_budget_snapshot(), TOTAL_LEDGER_MIB, 0, TOTAL_LEDGER_MIB);
    assert!(second.send(TransportEvent::TextDelta("z".to_owned())));
    assert!(
        rig.until(|rig| normal_payload_event(rig, EventKind::RoundAborted).len() == 1),
        "the replacement ledger refuses the next byte: {:?}",
        rig.refused()
    );
    let aborted = normal_payload_event(&rig, EventKind::RoundAborted);
    assert_eq!(
        aborted[0].data["payload_budget"],
        json!({"scope": "host_total", "limit_bytes": TOTAL_LEDGER_MIB}),
        "the new stream reports the replacement total, not the old 24MiB ledger"
    );
    assert_eq!(rig.host.accepted_payload_reserved(), 0);
    finish_ledger_callers(&mut rig);
    assert_ledger(&rig.host.payload_budget_snapshot(), 0, 0, TOTAL_LEDGER_MIB);
}
