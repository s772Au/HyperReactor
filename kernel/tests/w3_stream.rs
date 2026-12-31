//! W3 black-box acceptance: Ring 1 macro publication, Ring 2 symbol binding,
//! macro steps, revocation, streaming seals, same-round parallelism and broken
//! streams, all through a real Host with a scripted model and recording device.
use hyperreactor_kernel::programs::Policy as ProgramPolicy;
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SignalSpec,
            SourceKind, TargetKind, Tools,
        },

    },
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, SymbolConfig as HCfgSymbol},
        parser::{CompactParser, Event as ParseEvent, FunctionsParser, SymbolsParser},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{ActScript, RecordingDevice, RecordingOutput, scene},
    },
    prompt::BindError,
    macros::{DataScope, Principal},
    contract::perm::Level,
    obs::{EventKind, ObsEvent},
    entries::Access,
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::{Event, RegisterError},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "test_helpers/scripted_fixtures.rs"]
mod scripted_fixtures;

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use scripted_fixtures::{args_done, done, limits, program_trigger, symbols_config};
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
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config
}

struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: ScriptedTransport,
    now: u64,
}

impl Rig {
    fn new(
        symbols: Vec<HCfgSymbol>,
        scripts: Vec<Vec<Step>>,
        registry: ProgramRegistry,
    ) -> Self {
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.symbols = symbols;
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let transport = ScriptedTransport::new(scripts);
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
        self.register_with_rights(slot, ring, Rights::ALL, config)
    }

    fn register_with_rights(
        &mut self,
        slot: usize,
        ring: Ring,
        rights: Rights,
        config: TriggerConfig,
    ) -> Handle {
        self.host
            .register(slot, ring, rights, Arc::new(config), self.now)
            .expect("trigger is registered")
    }

    fn fire(&mut self, channel: &str) -> usize {
        let now = self.now;
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            now,
        )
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

    fn events(&self, name: &str) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::Other(name.to_owned()))
            .collect()
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.transport.requests()
    }

    fn refused(&self) -> Vec<ObsEvent> {
        self.events("intent.refused")
    }
}

fn macros_registry(log: Arc<Mutex<Vec<String>>>) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    let scan_log = log.clone();
    let scan = Arc::new(move |ctx: &mut ProgramCtx| {
        scan_log
            .lock()
            .unwrap()
            .push(format!("program:scan:{}", ctx.args().map(|v| v.to_string()).unwrap_or_default()));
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
    let receiver = Arc::new(move |ctx: &mut ProgramCtx| {
        signal_log
            .lock()
            .unwrap()
            .push(format!("program:signal:{}", ctx.args().map(|v| v.to_string()).unwrap_or_default()));
        Ok(())
    });
    registry.install(
        ProgramSpec::new(42, limits()).entry(EntrySpec {
            name: "receive".to_owned(),
            access: Access::Concurrent(std::num::NonZeroUsize::new(4).unwrap()),
            default: ProgramPolicy::Parallel,
            rights: Rights::ALL,
            body: Body::Thread(receiver),
        }),
    );
    registry
}

fn wait_rounds(rig: &mut Rig, rounds: usize) {
    let ok = rig.until(|rig| {
        rig.host.llm_rounds().is_empty()
            && rig.host.rounds().is_empty()
            && rig.events("macro.finished").len() >= rounds
    });
    assert!(
        ok,
        "macro rounds settled; macro.finished={} refused={:?} events={:?}",
        rig.events("macro.finished").len(),
        rig.refused(),
        rig.host.bus().snapshot(0).into_iter().map(|e| e.kind.as_str().to_owned()).collect::<Vec<_>>()
    );
}

#[test]
fn w32_ring1_publishes_a_macro_that_binds_ring2_character_and_runs_real_steps() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = macros_registry(log.clone());
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let define = args_done(
        "d1",
        "define",
        json!({
            "target": "T2",
            "code": "A",
            "steps": [
                {"program": {"program": "41", "function": "scan", "args": [1, 2]}},
                {"signal": {"to": "T3", "payload": {"go": true}}},
                {"click": {"x": 30, "y": 40}}
            ]
        }),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![
            Step::Event(TransportEvent::TextDelta("A".to_owned())),
            Step::Wait(Duration::from_millis(80)),
            Step::Event(done()),
        ],
    ];
    let mut rig = Rig::new(symbols, scripts, registry);
    // T1 Ring 1 (Functions), T2 Ring 2 (Symbols), T3 signal receiver,
    // T4 program endpoint for the macro's program step.
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    let _t1 = rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    let t2 = rig.register(1, Ring::Reactor, ring2);
    let t3 = rig.register(2, Ring::Reactor, program_trigger(42, "receive", false));
    let _t4 = rig.register(3, Ring::Reactor, program_trigger(41, "scan", true));
    rig.host
        .harness_mut()
        .allow(t2, t3, "signal")
        .expect("Ring 2 may signal the receiver");
    assert_eq!(rig.fire("r1"), 1);
    assert!(
        rig.until(|rig| !rig.events("macro.published").is_empty()),
        "Ring 1 published the macro: refused={:?}",
        rig.refused()
    );
    let published = &rig.events("macro.published")[0];
    assert_eq!(published.data["id"], "T2.A");
    assert_eq!(published.data["version"], 1);
    assert_eq!(published.data["grants"], json!(["T2"]));
    assert_eq!(published.data["bind"], json!({"target": "T2", "code": "A"}));
    let _ = rig.until(|rig| rig.host.llm_rounds().is_empty());
    assert_eq!(rig.requests().len(), 1, "only Ring 1 has called the model so far");
    assert_eq!(rig.fire("r2"), 1);
    wait_rounds(&mut rig, 1);
    let requests = rig.requests();
    assert_eq!(requests.len(), 2, "Ring 2 made one request, no extra tool-selection round: {}", requests.len());
    assert_eq!(
        actions_menu(&requests[1]),
        "Actions: [x=static click] | Actions: [A=T2.A]",
        "the legacy binding renders exactly one code=label pair"
    );
    assert!(!format!("{:?}", requests[1].input).contains("A=A=T2.A"));
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["id"], "T2.A");
    assert_eq!(finished.data["version"], 1);
    assert_eq!(finished.data["kind"], "returned", "outcome: {}", finished.data);
    assert_eq!(finished.data["counters"]["programs"], 1);
    assert_eq!(finished.data["counters"]["effects"], 1);
    assert_eq!(finished.data["counters"]["steps"], 4);
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2, "program once and signal receiver once: {log:?}");
    assert!(log.iter().any(|line| line.starts_with("program:scan:")));
    assert!(log.iter().any(|line| line.starts_with("program:signal:")));
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1, "one device act");
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
    assert!(rig.refused().is_empty(), "no intent refused: {:?}", rig.refused());
    let _ = t2;
}

/// Hand-driven model transport for the streaming and gating cases.
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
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
}

struct ManualRig {
    host: Host,
    device: Arc<RecordingDevice>,
    output: Arc<RecordingOutput>,
    transport: ManualTransport,
    now: u64,
}

impl ManualRig {
    fn new(symbols: Vec<HCfgSymbol>, registry: ProgramRegistry) -> Self {
        Self::with_call_timeout(symbols, registry, 0)
    }

    fn with_call_timeout(symbols: Vec<HCfgSymbol>, registry: ProgramRegistry, timeout_ms: u64) -> Self {
        let mut config = HostConfig::default();
        config.programs.call_timeout_ms = timeout_ms;
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.symbols = symbols;
        config.security.policy = open_policy();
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
            output,
            transport,
            now,
        }
    }

    fn spoken(&self) -> Vec<String> {
        self.output.spoken()
    }

    fn register(&mut self, slot: usize, ring: Ring, config: TriggerConfig) -> Handle {
        self.register_with_rights(slot, ring, Rights::ALL, config)
    }

    fn register_with_rights(
        &mut self,
        slot: usize,
        ring: Ring,
        rights: Rights,
        config: TriggerConfig,
    ) -> Handle {
        self.host
            .register(slot, ring, rights, Arc::new(config), self.now)
            .expect("trigger is registered")
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.transport.requests()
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

    fn until(&mut self, mut done: impl FnMut(&ManualRig) -> bool) -> bool {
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

fn symbols_trigger(channel: &str, tail: Vec<&str>) -> TriggerConfig {
    let mut config = model_trigger(channel, Protocol::Symbols, tail);
    config.limits.max_fires = Some(1);
    config
}

#[test]
fn w31_a_valid_static_symbol_config_runs_without_manual_define_tool() {
    let symbols = symbols_config(vec![(
        "click_5_6",
        "a",
        "click 5,6",
        json!({"click": {"x": 5, "y": 6}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    rig.register(0, Ring::Reactor, symbols_trigger("r", vec!["click_5_6"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1), "model request started");
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("a".to_owned())));
    rig.step();
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1, "the static symbol dispatched on its character");
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((5.0, 6.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open");
    assert_eq!(
        rig.host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.kind == EventKind::RoundCommitted)
            .count(),
        0
    );
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1, "exactly one dispatch");
    assert_eq!(
        rig.host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.kind == EventKind::RoundCommitted)
            .count(),
        1
    );
}

#[test]
fn w31_unusable_symbol_configs_are_refused_at_registration_with_zero_requests() {
    // Unknown tail name.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let err = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(symbols_trigger("r", vec!["nope"])), rig.now)
        .unwrap_err();
    assert!(matches!(err, RegisterError::Binding(BindError::UnknownTool(ref name)) if name == "nope"), "{err:?}");
    // A direct builtin offer is not a symbol mapping.
    let err = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(symbols_trigger("r", vec!["click"])), rig.now)
        .unwrap_err();
    assert!(matches!(err, RegisterError::Binding(BindError::UnsupportedSymbol(ref name)) if name == "click"), "{err:?}");
    // No symbol at all.
    let err = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(symbols_trigger("r", vec![])), rig.now)
        .unwrap_err();
    assert!(matches!(err, RegisterError::Binding(BindError::NoSymbols)), "{err:?}");
    assert!(rig.device.acts().is_empty(), "no request was sent: {:?}", rig.host.bus().snapshot(0));

    // Conflicting characters.
    let symbols = symbols_config(vec![
        ("s1", "a", "one", json!({"click": {"x": 1, "y": 1}})),
        ("s2", "a", "two", json!({"click": {"x": 2, "y": 2}})),
    ]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let err = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(symbols_trigger("r", vec!["s1", "s2"])), rig.now)
        .unwrap_err();
    assert!(matches!(err, RegisterError::Binding(BindError::DuplicateSymbol('a'))), "{err:?}");
    assert!(rig.host.llm_rounds().is_empty());

    // A symbol whose action needs a right the Trigger does not hold.
    let symbols = symbols_config(vec![(
        "say",
        "s",
        "speak",
        json!({"speak": {"text": "hi"}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let err = rig
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT,
            Arc::new(symbols_trigger("r", vec!["say"])),
            rig.now,
        )
        .unwrap_err();
    assert!(matches!(err, RegisterError::Binding(BindError::NoUsableSymbol)), "{err:?}");
    assert!(rig.host.llm_rounds().is_empty());
}

#[test]
fn w34_parser_splits_utf8_and_never_seals_half_json_or_half_commands() {
    // Compact: a multi-byte character split across raw byte deltas seals once
    // the semicolon arrives, with the full UTF-8 text.
    let mut compact = CompactParser::new();
    assert!(compact.delta(1, b"S h\xc3").intents().is_empty());
    let step = compact.delta(2, b"\xa9;");
    assert_eq!(step.error(), None);
    assert_eq!(step.intents().len(), 1);
    match &step.intents()[0].kind {
        hyperreactor_kernel::host::intent::IntentKind::Effect(effect) => {
            assert_eq!(effect.op, hyperreactor_kernel::host::intent::Op::Speak);
            assert_eq!(effect.text.as_deref(), Some("hé"));
        }
        other => panic!("expected speak, got {other:?}"),
    }
    // A command with a truncated UTF-8 sequence is malformed and seals nothing.
    let mut bad = CompactParser::new();
    let step = bad.delta(1, b"S \xc3;");
    assert!(step.intents().is_empty());
    assert!(step.error().is_some(), "a half UTF-8 character is rejected");
    // A command without its terminator never executes and the stream is incomplete.
    let mut half = CompactParser::new();
    assert!(half.delta(1, "S hé".as_bytes()).intents().is_empty());
    assert!(half.finish().is_err(), "an unterminated command is incomplete");

    // Symbols: the bound character before a split multi-byte character runs,
    // the half character does not, and the error closes the stream.
    let mut symbols = SymbolsParser::new([(
        'a',
        hyperreactor_kernel::host::intent::IntentKind::Effect(
            hyperreactor_kernel::host::intent::Effect::new(
                hyperreactor_kernel::host::intent::Op::Click,
                hyperreactor_kernel::host::intent::Target::Point { x: 1, y: 2 },
                None,
                None,
            ),
        ),
    )])
    .unwrap();
    let step = symbols.delta(1, b"a\xc3");
    assert_eq!(step.intents().len(), 1, "the complete byte before the half character ran");
    assert!(step.error().is_some(), "the leading byte of a multi-byte character is rejected");
    assert_eq!(step.intents()[0].kind, hyperreactor_kernel::host::intent::IntentKind::Effect(hyperreactor_kernel::host::intent::Effect::new(hyperreactor_kernel::host::intent::Op::Click, hyperreactor_kernel::host::intent::Target::Point { x: 1, y: 2 }, None, None)));

    // Functions: a JSON argument stream split inside UTF-8 bytes is buffered
    // and seals only on FunctionArgsDone; half a JSON never seals.
    let mut functions = FunctionsParser::new();
    assert!(functions.args_delta(1, "c1", b"{\"action\":{\"speak\":{\"text\":\"h\xc3").intents().is_empty());
    assert!(functions.args_delta(2, "c1", b"\xa9\"}}}").intents().is_empty());
    let sealed = functions.feed(
        3,
        &ParseEvent::FunctionArgsDone {
            call_id: "c1".to_owned(),
            name: "speak".to_owned(),
            arguments: String::new(),
        },
    );
    assert_eq!(sealed.error(), None);
    assert_eq!(sealed.intents().len(), 1);
    match &sealed.intents()[0].kind {
        hyperreactor_kernel::host::intent::IntentKind::Effect(effect) => {
            assert_eq!(effect.op, hyperreactor_kernel::host::intent::Op::Speak);
            assert_eq!(effect.text.as_deref(), Some("hé"));
        }
        other => panic!("expected speak, got {other:?}"),
    }
    let mut half_json = FunctionsParser::new();
    assert!(half_json.args_delta(1, "c1", b"{\"action\":{\"click\":{\"x\":1").intents().is_empty());
    let step = half_json.feed(2, &ParseEvent::Completed { usage: None });
    assert!(step.error().is_some(), "a stream ending in half JSON is incomplete");
    let mut reasoning = FunctionsParser::new();
    let step = reasoning.feed(1, &ParseEvent::ReasoningDelta("{\"action\":{\"click\":{\"x\":9,\"y\":9}}}".to_owned()));
    assert!(step.intents().is_empty(), "reasoning text is never executed");
}

#[test]
fn w34_streaming_symbols_seals_two_characters_in_one_delta_and_split_chunks() {
    let symbols = symbols_config(vec![
        ("s_a", "a", "click 11,22", json!({"click": {"x": 11, "y": 22}})),
        ("s_b", "b", "click 33,44", json!({"click": {"x": 33, "y": 44}})),
    ]);
    // Two completed characters arriving in one delta dispatch in order while
    // the stream is still open.
    let mut rig = ManualRig::new(symbols.clone(), ProgramRegistry::new());
    rig.register(0, Ring::Reactor, symbols_trigger("r", vec!["s_a", "s_b"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("ab".to_owned())));
    rig.step();
    assert!(
        rig.until(|rig| rig.device.acts().len() == 2),
        "two completed characters dispatch while the stream is still open"
    );
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 2, "two completed characters, two dispatches");
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((11.0, 22.0)));
    assert_eq!(acts[1].at.map(|p| (p.x, p.y)), Some((33.0, 44.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "first action precedes stream end");
    assert_eq!(
        rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::RoundCommitted).count(),
        0
    );
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 2, "each character dispatched exactly once");

    // The same two characters split across two deltas still dispatch once each.
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    rig.register(0, Ring::Reactor, symbols_trigger("r", vec!["s_a", "s_b"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("a".to_owned())));
    rig.step();
    assert_eq!(rig.device.acts().len(), 1, "one character sealed before the second arrived");
    assert_eq!(rig.host.llm_rounds().len(), 1);
    assert!(sink.send(TransportEvent::TextDelta("b".to_owned())));
    rig.step();
    assert!(
        rig.until(|rig| rig.device.acts().len() == 2),
        "the second character dispatches while the stream is still open"
    );
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[1].at.map(|p| (p.x, p.y)), Some((33.0, 44.0)));
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 2, "no duplicate dispatch for either character");
}

#[test]
fn w34_unknown_character_last_keeps_applied_receipt_and_never_replays() {
    let symbols = symbols_config(vec![(
        "s_a",
        "a",
        "click 5,6",
        json!({"click": {"x": 5, "y": 6}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let handle = rig.register(0, Ring::Reactor, symbols_trigger("r", vec!["s_a"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("a".to_owned())));
    rig.step();
    assert_eq!(rig.device.acts().len(), 1, "the valid character applied");
    assert!(rig.until(|rig| rig.host.kernel().receipts(handle, 0, u64::MAX).count() == 1));
    let receipts = |rig: &ManualRig| {
        rig.host
            .kernel()
            .receipts(handle, 0, u64::MAX)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(receipts(&rig).len(), 1);
    assert!(receipts(&rig)[0].reported_success);
    // The multi-byte, unbound character is one illegal symbol; it aborts the
    // stream without erasing or replaying the applied action.
    assert!(sink.send(TransportEvent::TextDelta("é".to_owned())));
    assert!(rig.until(|rig| {
        rig.host.llm_rounds().is_empty()
            && rig.host
                .bus()
                .snapshot(0)
                .iter()
                .any(|e| e.kind == EventKind::RoundAborted)
    }));
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 1, "the unknown character executed nothing and nothing replayed");
    assert_eq!(receipts(&rig).len(), 1);
    assert!(receipts(&rig)[0].reported_success, "the applied receipt survives the later error");
    let snapshot = rig.host.bus().snapshot(0);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::RoundCommitted).count(), 0);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::RoundAborted).count(), 1);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 1);
}

#[test]
fn w34_functions_and_compact_host_streams_dispatch_before_end_and_hold_partial_input() {
    // Functions: partial JSON does nothing, sealing dispatches once immediately,
    // and completion commits the round.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let mut config = model_trigger("f", Protocol::Functions, vec!["click"]);
    config.limits.max_fires = Some(1);
    rig.register(0, Ring::Reactor, config);
    rig.fire("f");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::FunctionArgsDelta {
        call_id: "c1".to_owned(),
        delta: "{\"action\":{\"click\":{\"x\":7,".to_owned(),
    }));
    rig.step();
    assert!(rig.device.acts().is_empty(), "half a JSON command is never executed");
    assert_eq!(rig.host.llm_rounds().len(), 1);
    assert!(sink.send(TransportEvent::FunctionArgsDelta {
        call_id: "c1".to_owned(),
        delta: "\"y\":8}}}".to_owned(),
    }));
    rig.step();
    assert!(rig.device.acts().is_empty(), "complete arguments without the closing event are not sealed");
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: "c1".to_owned(),
        name: "click".to_owned(),
        arguments: String::new(),
    }));
    rig.step();
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((7.0, 8.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "the Functions action precedes stream end");
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1);

    // Compact: the same click is not executed without its semicolon, runs when
    // the semicolon arrives while the stream is open, and commits on completion.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let mut config = model_trigger("c", Protocol::Compact, vec!["click"]);
    config.limits.max_fires = Some(1);
    rig.register(0, Ring::Reactor, config);
    rig.fire("c");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("C 7 8".to_owned())));
    rig.step();
    assert!(rig.device.acts().is_empty(), "a compact command without its semicolon executes nothing");
    assert!(sink.send(TransportEvent::TextDelta(";".to_owned())));
    rig.step();
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((7.0, 8.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "the Compact action precedes stream end");
    assert!(sink.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1);

    // Functions: half JSON at stream end aborts without dispatching.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let mut config = model_trigger("h", Protocol::Functions, vec!["click"]);
    config.limits.max_fires = Some(1);
    rig.register(0, Ring::Reactor, config);
    rig.fire("h");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::FunctionArgsDelta {
        call_id: "c1".to_owned(),
        delta: "{\"action\":{\"click\":{\"x\":1,".to_owned(),
    }));
    rig.step();
    assert!(sink.send(done()));
    assert!(rig.until(|rig| {
        rig.host.llm_rounds().is_empty()
            && rig.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundAborted)
    }));
    assert!(rig.device.acts().is_empty(), "half JSON at stream end executes nothing");
}

fn rich_trigger_define(spec: Value) -> TransportEvent {
    args_done("d", "define", spec)
}

fn rich_macro(id: &str, version: u32, steps: Value, returns: &str, rights: Value, effects: Value, data_scope: Value) -> Value {
    json!({
        "macro": {
            "id": id,
            "version": version,
            "name": id,
            "owner": "T1",
            "ring": "supervisor",
            "params": [],
            "returns": returns,
            "steps": steps,
            "effects": effects,
            "data_scope": data_scope,
            "budget": {
                "max_model_rounds": 2,
                "max_program_calls": 2,
                "max_effects": 2,
                "max_wall_ms": 5000,
                "max_steps": 8
            },
            "lifetime": {},
            "required_rights": rights
        },
        "bind": {"target": "T2", "code": "M"},
        "grant": ["T2"]
    })
}

#[test]
fn w32_unauthorized_publisher_and_over_privileged_macro_step_are_refused() {
    // A Ring 2 model cannot publish: the registry refuses and nothing is recorded.
    let mut rig = Rig::new(Vec::new(), vec![vec![Step::Event(args_done("d1", "define", json!({"target":"T2","code":"A","steps":[{"click":{"x":1,"y":2}}]}))), Step::Event(done())]], ProgramRegistry::new());
    let mut ring2 = model_trigger("r2", Protocol::Functions, vec![]);
    ring2.limits.max_fires = Some(1);
    rig.register(0, Ring::Reactor, ring2);
    // T2 exists, so the refusal is the publisher's Ring, not a missing target.
    let mut t2_dummy = model_trigger("other", Protocol::Functions, vec![]);
    t2_dummy.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, t2_dummy);
    assert_eq!(rig.fire("r2"), 1);
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && !rig.refused().is_empty()));
    assert!(rig.events("macro.published").is_empty());
    assert_eq!(rig.host.macro_runner().registry().len(), 0, "no version was registered");
    let refusal = &rig.refused()[0];
    let reason = refusal.data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("RingNotAllowed")
            || reason.contains("Ring reactor")
            || reason.contains("may not publish"),
        "specific publish refusal: {reason}"
    );
    assert!(rig.device.acts().is_empty());

    // Ring 1 may publish a click, but the Ring 2 caller lacks HID: the step is
    // denied at execution and the device sees nothing.
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = macros_registry(log);
    let symbols = symbols_config(vec![(
        "static_display",
        "x",
        "static display",
        json!({"display": {"text": "static"}}),
    )]);
    let define = args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 3, "y": 4}}]}),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Wait(Duration::from_millis(60)), Step::Event(done())],
    ];
    let mut rig = Rig::new(symbols, scripts, registry);
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_display"]);
    ring2.limits.max_fires = Some(1);
    // Enough for FIRE/RENEW/COMMIT/HUD, but no HID, SIGNAL, RUN or INFERENCE.
    let handle = rig
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::HUD,
            Arc::new(ring2),
            rig.now,
        )
        .expect("static display symbol is usable with HUD");
    let _ = handle;
    rig.register(2, Ring::Reactor, program_trigger(41, "scan", true));
    assert_eq!(rig.fire("r1"), 1);
    assert!(
        rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()),
        "Ring 1 published the over-privileged macro: refused={:?}",
        rig.refused()
    );
    assert_eq!(rig.fire("r2"), 1);
    let settled = rig.until(|rig| {
        !rig.events("macro.finished").is_empty() && rig.host.llm_rounds().is_empty()
    });
    assert!(
        settled,
        "the macro finished refused: events={:?} refused={:?} llm={}",
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.trigger.map(|h| h.slot()), e.round, e.data)).collect::<Vec<_>>(),
        rig.refused(),
        rig.host.llm_rounds().len()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    let steps = finished.data["steps"].to_string();
    assert!(steps.contains("Denied") && steps.contains("Hid"), "{}", finished.data);
    assert!(rig.device.acts().is_empty(), "over-privileged step never reached the device");
    assert!(!rig.refused().is_empty(), "the macro refusal is an explicit receipt");
}

#[test]
fn w33_explicit_model_substep_is_billed_separately_and_effect_waits_for_it() {
    let steps = json!([
        {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"},
         "body": {"kind": "model", "prompt": "answer briefly", "effort": "low", "tools": [], "inputs": []}},
        {"id": "act", "after": ["ask"], "rights": ["hid"],
         "body": {"kind": "effect", "op": "click", "args": {"x": 50, "y": 60}, "resources": ["hid"], "high_risk": false}},
        {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": {"$step": "ask"}}}
    ]);
    let def = rich_macro(
        "think",
        1,
        steps,
        "text",
        json!(["inference", "hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    let scripts = vec![
        vec![Step::Event(rich_trigger_define(def)), Step::Event(done())],
        vec![
            Step::Event(TransportEvent::TextDelta("M".to_owned())),
            Step::Wait(Duration::from_millis(100)),
            Step::Event(done()),
        ],
        vec![Step::Event(TransportEvent::TextDelta("macro-thought".to_owned())), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    assert_eq!(rig.fire("r1"), 1);
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "rich macro published: {:?}", rig.refused());
    let published = &rig.events("macro.published")[0];
    assert_eq!(published.data["id"], "think");
    assert_eq!(published.data["version"], 1);
    assert_eq!(published.data["grants"], json!(["T2"]));
    let before = rig.requests().len();
    assert_eq!(before, 1);
    assert_eq!(rig.fire("r2"), 1);
    wait_rounds(&mut rig, 1);
    let requests = rig.requests();
    assert_eq!(requests.len(), 3, "Ring1 publish, Ring2 call, explicit macro model step: {}", requests.len());
    assert_eq!(rig.host.macro_model_requests(), 1, "the model substep is billed separately");
    let model_request = &requests[2];
    assert_eq!(model_request.effort.as_deref(), Some("low"));
    let text = format!("{:?}", model_request.input);
    assert!(text.contains("answer briefly"), "macro prompt travels to the model: {text}");
    let model_events = rig.events("macro.model.request");
    assert_eq!(model_events.len(), 1);
    assert_eq!(model_events[0].data["step"], "ask");
    assert_eq!(model_events[0].data["max_rounds"], 2);
    assert_eq!(rig.events("macro.finished").len(), 1);
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
    assert_eq!(finished.data["value"], "macro-thought");
    assert_eq!(finished.data["counters"]["model_rounds"], 1);
    assert_eq!(finished.data["counters"]["effects"], 1);
    assert_eq!(finished.data["counters"]["steps"], 3);
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1, "the effect ran once after the model step");
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((50.0, 60.0)));
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
}

#[test]
fn w33_author_declared_low_risk_cannot_bypass_policy_or_approval() {
    let risky_steps = json!([
        {"id": "type", "rights": ["hid"],
         "body": {"kind": "effect", "op": "fill", "args": {"text": "secret"}, "resources": ["hid"], "high_risk": false}},
        {"id": "ret", "after": ["type"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def_no_scope = rich_macro(
        "pay",
        1,
        risky_steps.clone(),
        "bool",
        json!(["hid"]),
        json!({"actions": ["fill"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"read_only": false}),
    );
    // Ring 1 publishes with high_risk:false and a scope that does not allow
    // high risk: the host policy upgrades fill to high risk, so validation fails.
    let scripts = vec![vec![
        Step::Event(rich_trigger_define(def_no_scope)),
        Step::Event(done()),
    ]];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| !rig.refused().is_empty() && rig.host.llm_rounds().is_empty()), "risk policy refused the author label");
    let refused = rig.refused();
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("HighRiskOutsideScope")
            || reason.contains("high-risk")
            || reason.contains("allow_high_risk"),
        "{reason}"
    );
    assert!(rig.events("macro.published").is_empty());
    assert!(rig.host.macro_runner().registry().get("pay", 1).is_none());

    // A Ring 0 publisher still needs the host's approval; withdrawing approval
    // makes a new version with the same self-declared low risk fail again.
    let def_with_scope = rich_macro(
        "pay",
        1,
        risky_steps.clone(),
        "bool",
        json!(["hid"]),
        json!({"actions": ["fill"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": true}),
        json!({"read_only": false}),
    );
    let def_v2 = {
        let mut value = def_with_scope.clone();
        value["macro"]["version"] = json!(2);
        value
    };
    let scripts = vec![
        vec![Step::Event(rich_trigger_define(def_with_scope.clone())), Step::Event(done())],
        vec![Step::Event(rich_trigger_define(def_with_scope.clone())), Step::Event(done())],
        vec![Step::Event(rich_trigger_define(def_v2)), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring0 = model_trigger("r0", Protocol::Functions, vec![]);
    ring0.limits.max_fires = Some(5);
    ring0.lifecycle.renew_mode = RenewMode::Auto;
    let t0 = rig.register(0, Ring::System, ring0);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    let t2 = rig.register(1, Ring::Reactor, ring2);
    // First attempt without approval.
    rig.fire("r0");
    assert!(rig.until(|rig| !rig.refused().is_empty() && rig.host.llm_rounds().is_empty()));
    let refused = rig.refused();
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("HighRiskUnapproved") || reason.contains("high-risk effects without approval"), "{reason}");
    assert!(rig.host.macro_runner().registry().get("pay", 1).is_none());
    // Approve the Ring 0 publisher, then publish version 1.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), true));
    rig.fire("r0");
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()), "approved publish: {:?}", rig.refused());
    let published = &rig.events("macro.published")[0];
    assert_eq!(published.data["id"], "pay");
    assert_eq!(published.data["version"], 1);
    assert_eq!(published.data["policy_upgraded"], json!(["fill"]));
    assert_eq!(rig.host.macro_bindings(t2).len(), 1);
    assert_eq!(rig.host.macro_bindings(t2)[0].version, 1);
    // Withdraw approval: version 2 is refused and version 1 stays the binding.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), false));
    rig.fire("r0");
    assert!(rig.until(|rig| {
        rig.host.llm_rounds().is_empty()
            && rig.refused().iter().any(|e| e.data["reason"].as_str().is_some_and(|r| r.contains("HighRiskUnapproved") || r.contains("high-risk effects without approval")))
    }));
    assert_eq!(rig.events("macro.published").len(), 1, "no new version was published while unapproved");
    assert!(rig.host.macro_runner().registry().get("pay", 2).is_none());
    assert_eq!(rig.host.macro_bindings(t2)[0].version, 1, "old binding stays on v1");
}

#[test]
fn w31_host_config_json_keeps_and_validates_the_symbols_section() {
    let text = r#"{"symbols":[{"name":"static_x","code":"x","label":"static click","action":{"click":{"x":1,"y":1}}}]}"#;
    let config = HostConfig::from_json_str(text).expect("the document parses and shape-checks");
    assert_eq!(config.symbols.len(), 1, "from_json_str must not drop symbols");
    assert_eq!(config.symbols[0].name, "static_x");
    assert_eq!(config.symbols[0].code, "x");
    assert_eq!(config.symbols[0].action, json!({"click": {"x": 1, "y": 1}}));
    let direct: HostConfig = serde_json::from_str(text).expect("serde reads the same document");
    assert_eq!(config, direct, "from_json_str and serde remain equivalent");
    // Semantic validation catches a bad code and a non-action object.
    let bad = HostConfig::from_json_str(
        r#"{"symbols":[{"name":"bad","code":"AB","action":{"not_an_action":{}}}]}"#,
    )
    .expect("shape passes; semantic checks happen in resolve");
    let errors = bad.resolve(0).expect_err("bad symbols are rejected");
    let paths: Vec<&str> = errors.iter().map(|error| error.path.as_str()).collect();
    assert!(paths.contains(&"symbols[0].code"), "{paths:?}");
    assert!(paths.contains(&"symbols[0].action"), "{paths:?}");
}

#[test]
fn w32_bound_character_stays_callable_and_menu_agrees_on_later_rounds() {
    let define = args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 9, "y": 10}}]}),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(2);
    ring1.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(3);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()));
    for round in 1..=2 {
        rig.fire("r2");
        assert!(
            rig.until(|rig| rig.events("macro.finished").len() == round && rig.host.llm_rounds().is_empty()),
            "round {round}: finished={} refused={:?}",
            rig.events("macro.finished").len(),
            rig.refused()
        );
        let req = &rig.requests()[round];
        assert_eq!(
            actions_menu(req),
            "Actions: [x=static click] | Actions: [A=T2.A]",
            "round {round} advertises the exact bound character once"
        );
    }
    assert!(rig.refused().is_empty(), "the bound character is accepted every round: {:?}", rig.refused());
    assert_eq!(rig.events("macro.finished").len(), 2);
    assert!(rig.events("macro.finished").iter().all(|e| e.data["kind"] == "returned"), "{:?}", rig.events("macro.finished"));
    assert_eq!(rig.device.acts().len(), 2, "each round ran the macro once");
}

#[test]
fn w32_bound_character_is_accepted_in_an_automatic_grace_round() {
    let define = args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 9, "y": 10}}]}),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(2);
    rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()));
    rig.fire("r2");
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() >= 2 && rig.host.llm_rounds().is_empty()),
        "grace round: finished={} refused={:?} requests={}",
        rig.events("macro.finished").len(),
        rig.refused(),
        rig.requests().len()
    );
    assert!(rig.refused().is_empty(), "refused={:?}", rig.refused());
}

#[test]
fn w32_bound_character_is_accepted_in_a_second_periodic_round() {
    let define = args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 30, "y": 40}}]}),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("T1 round two".to_owned())), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(2);
    ring1.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(2);
    ring2.source.kind = SourceKind::Periodic;
    ring2.source.external = None;
    ring2.source.first_ms = Some(1150);
    ring2.source.period_ms = Some(20);
    ring2.limits.budget.rpm_class = RpmClass::Reserved;
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()));
    // Ring 1 runs a second round between Ring 2's periodic rounds, as in W9.
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1 && rig.host.llm_rounds().is_empty()), "first periodic macro round: {:?}", rig.refused());
    rig.fire("r1");
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 2 && rig.host.llm_rounds().is_empty()),
        "periodic rounds: finished={} refused={:?} requests={}",
        rig.events("macro.finished").len(),
        rig.refused(),
        rig.requests().len()
    );
    assert!(rig.refused().is_empty(), "refused={:?}", rig.refused());
    assert_eq!(rig.device.acts().len(), 2);
}

fn slow_registry(gate: Arc<AtomicBool>, log: Arc<Mutex<Vec<String>>>) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    let slow = Arc::new(move |ctx: &mut ProgramCtx| {
        log.lock().unwrap().push("slow:start".to_owned());
        let deadline = Instant::now() + BOUND;
        while !gate.load(Ordering::SeqCst) && !ctx.cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        gate.store(true, Ordering::SeqCst);
        log.lock().unwrap().push("slow:done".to_owned());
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

#[test]
fn w33_revoking_the_grant_mid_invocation_stops_uncommitted_step_and_never_replays() {
    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = slow_registry(gate.clone(), log.clone());
    let steps = json!([
        {"id": "s0", "rights": ["run", "signal"], "output": {"name": "first", "ty": "map"},
         "body": {"kind": "program", "program": "43", "function": "slow", "args": []}},
        {"id": "s1", "after": ["s0"], "rights": ["hid"],
         "body": {"kind": "effect", "op": "click", "args": {"x": 70, "y": 80}, "resources": ["hid"], "high_risk": false}},
        {"id": "done", "after": ["s1"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def = rich_macro(
        "gate",
        1,
        steps,
        "bool",
        json!(["run", "signal", "hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = ManualRig::new(symbols, registry);
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    let t2 = rig.register(1, Ring::Reactor, ring2);
    let _t4 = rig.register(2, Ring::Reactor, program_trigger(43, "slow", true));
    rig.fire("r1");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(rich_trigger_define(def)));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "published: {:?}", rig.events("macro.published"));
    rig.fire("r2");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|_rig| log.lock().unwrap().iter().any(|l| l == "slow:start")), "the program step started and blocks on its gate");
    assert!(rig.until(|rig| !rig.events("macro.step").is_empty()));
    assert!(rig.device.acts().is_empty(), "the effect after the running program has not been submitted");
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "gate", 1)
        .into_iter()
        .next()
        .expect("T2 holds the use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("the host revokes the grant");
    rig.step();
    gate.store(true, Ordering::SeqCst);
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "cancelled macro settles: finished={:?} refused={:?} log={:?}",
        rig.events("macro.finished"),
        rig.refused(),
        log.lock().unwrap().clone()
    );
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "cancelled", "{}", finished.data);
    let outcome = finished.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains("GrantRevoked"), "the revocation cancels the invocation: {outcome}");
    let steps = finished.data["steps"].to_string();
    assert!(steps.contains("s0") && (steps.contains("Cancelled") || steps.contains("Done")), "the running program step is recorded once: {steps}");
    assert!(steps.contains("Skipped(Aborted)"), "steps after the cancelled one are aborted, never started: {steps}");
    assert!(!steps.contains(r#""id":"s1","status":"Done""#), "the uncommitted effect step never succeeded: {steps}");
    assert!(rig.device.acts().is_empty(), "revoked invocation never submitted the click");
    let lines = log.lock().unwrap().clone();
    assert_eq!(lines.iter().filter(|l| l.as_str() == "slow:start").count(), 1, "the running program was not replayed: {lines:?}");
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert!(rig.device.acts().is_empty());
    assert!(rig.refused().iter().any(|e| e.data["reason"].as_str().is_some_and(|r| r.contains("cancelled"))), "the caller receives an explicit cancelled receipt: {:?}", rig.refused());
}

#[test]
fn w33_replacement_and_narrowed_scope_apply_to_new_rounds_while_old_char_keeps_its_version() {
    let v1 = rich_macro(
        "scope",
        1,
        json!([
            {"id": "click", "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": 5, "y": 5}, "resources": ["hid"], "high_risk": false}},
            {"id": "done", "after": ["click"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        "bool",
        json!(["hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    let mut v2 = v1.clone();
    v2["macro"]["version"] = json!(2);
    v2["macro"]["steps"][0]["body"]["args"] = json!({"x": 6, "y": 6});
    v2["macro"]["data_scope"]["origins"] = json!(["https://other.test"]);
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(2);
    ring1.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(2);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    let t2 = rig.register(1, Ring::Reactor, ring2);
    // Publish version 1 and let Ring 2 open an in-flight round under it.
    rig.fire("r1");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let publish1 = rig.transport.sink(0);
    assert!(publish1.send(rich_trigger_define(v1.clone())));
    assert!(publish1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()));
    rig.fire("r2");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let _old_round = rig.transport.sink(1);
    // Publish version 2 while the old round is still streaming: same id and
    // same bound character, narrower scope and a different click.
    rig.fire("r1");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 2), "old Round2 and Ring1 replacement overlap: {}", rig.host.llm_rounds().len());
    let publish2 = rig.transport.sink(2);
    assert!(publish2.send(rich_trigger_define(v2)));
    assert!(publish2.send(done()));
    assert!(rig.until(|rig| rig.events("macro.published").len() == 2 && rig.host.llm_rounds().len() == 1));
    assert_eq!(rig.host.macro_bindings(t2)[0].version, 2);
    // The old round emits the same character: it stays bound to version 1.
    assert!(rig.transport.sink(1).send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "old round invoked: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["version"], 1, "{}", finished[0].data);
    assert_eq!(finished[0].data["kind"], "returned", "{}", finished[0].data);
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((5.0, 5.0)));
    assert!(rig.transport.sink(1).send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // A new round after replacement emits the same character: version 2 runs
    // and its narrower data scope rejects the click before the device.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let new_round = rig.transport.sink(3);
    assert!(new_round.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 2), "new round invoked: {:?}", rig.refused());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[1].data["version"], 2, "{}", finished[1].data);
    assert_eq!(finished[1].data["kind"], "failed", "{}", finished[1].data);
    assert!(
        finished[1].data["steps"].to_string().contains("outside the macro data scope"),
        "the failed step carries the narrowed-scope reason: {}",
        finished[1].data
    );
    assert_eq!(rig.device.acts().len(), 1, "the narrower-scope click never reached the device");
    assert!(new_round.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert!(rig.refused().iter().any(|e| e.data["reason"].as_str().is_some_and(|r| r.contains("macro failed"))), "the new round receives the failed receipt: {:?}", rig.refused());
}

fn functions_trigger(channel: &str, tail: Vec<&str>) -> TriggerConfig {
    let mut config = model_trigger(channel, Protocol::Functions, tail);
    config.limits.max_fires = Some(1);
    config
}

fn wait_receipts(rig: &mut ManualRig, handle: Handle, count: usize) -> bool {
    rig.until(|rig| rig.host.kernel().receipts(handle, 0, u64::MAX).count() >= count)
}

#[test]
fn w35_independent_resources_overlap_while_the_hid_receipt_is_gated() {
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let _source = rig.register(0, Ring::Reactor, functions_trigger("r", vec!["click", "speak"]));
    rig.device.hold_acts(true);
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("c1", "click", json!({"x": 10, "y": 20}))));
    assert!(sink.send(args_done("c2", "speak", json!({"text": "overlap"}))));
    assert!(rig.until(|rig| rig.device.acts().len() == 1 && !rig.spoken().is_empty()), "the voice effect runs while HID is gated");
    let acts = rig.device.acts();
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert!(rig.device.held() >= 1, "the click receipt is still pending at the device");
    assert_eq!(rig.spoken(), vec!["overlap".to_owned()], "independent TTS resource applied while HID is in flight");
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open and the click pending");
    assert_eq!(rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::RoundCommitted).count(), 0);
    assert!(sink.send(done()));
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(wait_receipts(&mut rig, _source, 2), "both effects settle");
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert_eq!(rig.spoken(), vec!["overlap".to_owned()], "the voice effect ran exactly once");
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
    let snapshot = rig.host.bus().snapshot(0);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 2, "click and speak applied once each");
    let speak_applied = snapshot.iter().position(|e| e.kind == EventKind::EffectApplied && e.data["op"] == "speak").expect("speak applied");
    let click_applied = snapshot.iter().position(|e| e.kind == EventKind::EffectApplied && e.data["op"] == "click").expect("click applied");
    assert!(speak_applied < click_applied, "speak applied while click was still gated");
}

#[test]
fn w35_explicit_after_waits_for_the_receipt_before_a_different_resource_runs() {
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let source = rig.register(0, Ring::Reactor, functions_trigger("r", vec!["click", "speak"]));
    rig.device.hold_acts(true);
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("c1", "click", json!({"x": 11, "y": 22}))));
    assert!(sink.send(args_done("c2", "speak", json!({"after": [1], "text": "after click"}))));
    assert!(rig.until(|rig| rig.device.acts().len() == 1 && rig.device.held() >= 1));
    rig.step();
    rig.step();
    assert!(rig.spoken().is_empty(), "the speak depends on click receipt and must not run yet");
    assert_eq!(rig.device.acts().len(), 1, "only the predecessor reached the device");
    assert!(sink.send(done()));
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(|rig| !rig.spoken().is_empty()), "after the click receipt the dependent speak runs: refused={:?}", rig.refused());
    assert_eq!(rig.spoken(), vec!["after click".to_owned()]);
    assert!(wait_receipts(&mut rig, source, 2));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
}

#[test]
fn w35_same_resource_serializes_and_a_failed_dependency_skips_its_successor() {
    // Same HID resource: only the first click reaches the gated device.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let source = rig.register(0, Ring::Reactor, functions_trigger("r", vec!["click"]));
    rig.device.hold_acts(true);
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("c1", "click", json!({"x": 1, "y": 1}))));
    assert!(sink.send(args_done("c2", "click", json!({"x": 2, "y": 2}))));
    assert!(rig.until(|rig| rig.device.acts().len() == 1 && rig.device.held() >= 1));
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 1, "the conflicting second click never dispatches while the first is in flight");
    assert_eq!(rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectDispatched).count(), 1);
    assert!(sink.send(done()));
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(|rig| rig.device.acts().len() == 2));
    assert!(wait_receipts(&mut rig, source, 2));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    let acts = rig.device.acts();
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((1.0, 1.0)));
    assert_eq!(acts[1].at.map(|p| (p.x, p.y)), Some((2.0, 2.0)));
    assert_eq!(rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 2);
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());

    // A rejected click makes a dependent speak fail instead of running or waiting forever.
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    rig.device.script([ActScript::rejected("device said no")]);
    let source = rig.register(0, Ring::Reactor, functions_trigger("r", vec!["click", "speak"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("c1", "click", json!({"x": 3, "y": 4}))));
    assert!(sink.send(args_done("c2", "speak", json!({"after": [1], "text": "must not run"}))));
    assert!(sink.send(done()));
    assert!(
        rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()),
        "the round must not hang on a failed dependency: rounds={:?}",
        rig.host.rounds().iter().map(|r| r.id).collect::<Vec<_>>()
    );
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 1, "only the predecessor was submitted; the dependent never was and never replayed");
    assert_eq!(rig.device.acts()[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert!(rig.spoken().is_empty(), "the dependent speak never executed");
    let receipts: Vec<_> = rig.host.kernel().receipts(source, 0, u64::MAX).cloned().collect();
    assert_eq!(receipts.len(), 1, "only the dispatched predecessor has a device receipt");
    assert!(!receipts[0].reported_success, "predecessor rejected");
    let snapshot = rig.host.bus().snapshot(0);
    let rejected: Vec<_> = snapshot
        .iter()
        .filter(|e| e.kind == EventKind::EffectRejected)
        .collect();
    assert_eq!(rejected.len(), 2, "predecessor and skipped dependent each have one terminal event");
    let click = rejected.iter().find(|e| e.data["op"] == "click").expect("click terminal");
    assert_eq!(click.data["effect_id"], json!(1));
    assert!(click.data["reason"].as_str().is_some_and(|reason| reason.contains("device said no")));
    let speak = rejected.iter().find(|e| e.data["op"] == "speak").expect("dependent speak has its own terminal event");
    assert_eq!(speak.data["effect_id"], json!(2), "the skipped effect keeps its queued id");
    assert!(
        speak.data["reason"].as_str().is_some_and(|reason| reason.contains("skipped before dispatch") && reason.contains("dependency")),
        "the terminal reason names the failed dependency: {}",
        speak.data
    );
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::EffectRejected && e.data["op"] == "speak").count(), 1, "exactly one terminal event for the dependent");
    assert!(!snapshot.iter().any(|e| e.kind == EventKind::EffectApplied && e.data["op"] == "click"), "no click applied");
    assert!(!snapshot.iter().any(|e| e.kind == EventKind::EffectApplied && e.data["op"] == "speak"), "no speak applied");
    let committed: Vec<_> = snapshot.iter().filter(|e| e.kind == EventKind::RoundCommitted).collect();
    assert_eq!(committed.len(), 1, "the round commits once with the failure recorded");
    assert_eq!(committed[0].data["effects"], json!(1), "only the dispatched click counts as a committed effect");
    let queued: Vec<_> = snapshot.iter().filter(|e| e.kind == EventKind::EffectQueued).collect();
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].data["effect_id"], json!(1));
    assert_eq!(queued[1].data["effect_id"], json!(2));
    let _ = source;
}
#[test]
fn w36_a_broken_stream_aborts_only_its_own_round_and_never_replays_its_applied_effect() {
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let first = rig.register(0, Ring::Reactor, functions_trigger("one", vec!["click"]));
    rig.register(1, Ring::Reactor, functions_trigger("two", vec!["click"]));
    rig.fire("one");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink_one = rig.transport.sink(0);
    rig.fire("two");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 2));
    let sink_two = rig.transport.sink(1);
    assert!(sink_one.send(args_done("a1", "click", json!({"x": 1, "y": 2}))));
    assert!(wait_receipts(&mut rig, first, 1));
    let receipts_before = rig.host.kernel().receipts(first, 0, u64::MAX).count();
    assert_eq!(rig.device.acts().len(), 1);
    // The first stream breaks after its action was already dispatched and applied.
    assert!(sink_one.send(TransportEvent::Failed { error: "connection reset".to_owned() }));
    assert_eq!(sink_two.send(args_done("b1", "click", json!({"x": 3, "y": 4}))), true);
    assert!(
        rig.until(|rig| {
            rig.device.acts().len() == 2
                && rig.host.llm_rounds().len() == 1
                && rig.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundAborted)
        }),
        "the second round continues independently after the first aborts"
    );
    assert_eq!(rig.host.llm_rounds().len(), 1, "only the second round is still streaming");
    assert!(sink_two.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()), "the surviving round commits; refused={:?}", rig.refused());
    rig.step();
    rig.step();
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 2, "one click from each round; the broken round never replayed");
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((1.0, 2.0)));
    assert_eq!(acts[1].at.map(|p| (p.x, p.y)), Some((3.0, 4.0)));
    let snapshot = rig.host.bus().snapshot(0);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::RoundAborted).count(), 1, "only the broken stream aborted");
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::RoundCommitted).count(), 1, "the other round committed");
    assert_eq!(rig.host.kernel().receipts(first, 0, u64::MAX).count(), receipts_before, "the applied receipt survives and nothing is replayed");
    // The independent completed round is the one with a commit; its trigger is slot 1.
    assert!(snapshot.iter().any(|e| e.kind == EventKind::RoundCommitted && e.trigger.map(|h| h.slot()) == Some(1)));
}

#[test]
fn w36_uncertain_effect_is_not_replayed_while_another_round_still_commits() {
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    rig.device.script([ActScript::uncertain("partial drag ended at midpoint")]);
    let first = rig.register(0, Ring::Reactor, functions_trigger("one", vec!["click"]));
    let second = rig.register(1, Ring::Reactor, functions_trigger("two", vec!["click"]));
    rig.fire("one");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink_one = rig.transport.sink(0);
    rig.fire("two");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 2));
    let sink_two = rig.transport.sink(1);
    assert!(sink_one.send(args_done("a1", "click", json!({"x": 5, "y": 6}))));
    assert!(rig.until(|rig| rig.host.kernel().receipts(first, 0, u64::MAX).count() == 1), "the uncertain effect settles");
    let uncertain = rig.host.kernel().receipts(first, 0, u64::MAX).next().cloned().expect("receipt");
    assert!(!uncertain.reported_success, "an uncertain drag is not reported as success");
    assert!(rig.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::EffectUncertain), "the uncertain outcome is visible");
    // The second round does not share the first round's failure and commits.
    assert!(sink_two.send(args_done("b1", "click", json!({"x": 7, "y": 8}))));
    assert!(rig.until(|rig| rig.host.kernel().receipts(second, 0, u64::MAX).count() == 1));
    assert!(sink_two.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1), "the second round committed while the first remains open");
    let committed_two = rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundCommitted).count();
    assert_eq!(committed_two, 1, "the independent round committed");
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 2, "the uncertain effect was never replayed");
    assert_eq!(rig.host.kernel().receipts(first, 0, u64::MAX).count(), 1);
    assert!(sink_one.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()));
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 2, "even after the first round ends nothing was replayed");
    let acts = rig.device.acts();
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((5.0, 6.0)));
    assert_eq!(acts[1].at.map(|p| (p.x, p.y)), Some((7.0, 8.0)));
    let snapshot = rig.host.bus().snapshot(0);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::EffectUncertain).count(), 1);
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::EffectApplied && e.data["op"] == "click").count(), 1, "only the second round's click applied");
}

#[test]
fn w36_estop_withdraws_unstarted_actions_releases_held_inputs_and_replays_nothing() {
    let mut rig = ManualRig::new(Vec::new(), ProgramRegistry::new());
    let source = rig.register(0, Ring::Reactor, functions_trigger("r", vec!["hold_button", "click"]));
    rig.fire("r");
    assert!(rig.until(|rig| rig.host.llm_rounds().len() == 1));
    let sink = rig.transport.sink(0);
    // One held button reaches the device and is applied.
    assert!(sink.send(args_done("c1", "hold_button", json!({"text": "left"}))));
    assert!(wait_receipts(&mut rig, source, 1));
    assert!(rig.host.kernel().receipts(source, 0, u64::MAX).next().is_some_and(|r| r.reported_success));
    assert_eq!(rig.device.acts().len(), 1);
    assert_eq!(rig.device.acts()[0].op, hyperreactor_kernel::adapter::ActOp::HoldButton);
    // A second act is dispatched but not started; a third waits in the kernel lane.
    rig.device.hold_acts(true);
    assert!(sink.send(args_done("c2", "click", json!({"x": 9, "y": 9}))));
    assert!(rig.until(|rig| rig.device.acts().len() == 2 && rig.device.held() >= 1));
    assert!(sink.send(args_done("c3", "click", json!({"x": 8, "y": 8}))));
    rig.step();
    rig.step();
    assert_eq!(rig.device.acts().len(), 2, "the third click is waiting in the kernel lane, not at the device");
    let now = rig.now;
    let _ = now;
    rig.host.estop("w3 emergency stop");
    assert!(
        rig.until(|rig| {
            rig.host.llm_rounds().is_empty()
                && rig.device.held() == 0
                && rig.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundAborted)
        }),
        "estop settles the cancelled round: rounds={:?} held={} events={:?}",
        rig.host.rounds().iter().map(|r| r.id).collect::<Vec<_>>(),
        rig.device.held(),
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    assert_eq!(rig.device.estops(), vec!["w3 emergency stop".to_owned()], "the device received the emergency stop");
    let requests = rig.device.requests();
    let releases: Vec<_> = requests.iter().filter_map(|(_, request, _)| match request {
        hyperreactor_kernel::adapter::DeviceRequest::Release(release) => Some(release.clone()),
        _ => None,
    }).collect();
    assert!(releases.iter().any(|release| release.keys.is_none() && release.buttons.is_none()),
        "estop sends a full release request: {releases:?}");
    assert!(
        releases.iter().any(|release| release.keys == Some(vec![])
            && release.buttons == Some(vec![hyperreactor_kernel::adapter::MouseButton::Left])),
        "round cleanup names only its own button: {releases:?}"
    );
    assert_eq!(rig.device.held(), 0, "no held input remains after estop");
    assert_eq!(rig.device.acts().len(), 2, "the kernel-waiting third click was withdrawn before dispatch");
    let snapshot = rig.host.bus().snapshot(0);
    let applied: Vec<_> = snapshot.iter().filter(|e| e.kind == EventKind::EffectApplied).collect();
    assert_eq!(applied.len(), 1, "only the already-applied held button is recorded as applied");
    assert_eq!(applied[0].data["op"], "hold_button");
    let click_ops = rig.device.acts().iter().filter(|a| a.op == hyperreactor_kernel::adapter::ActOp::Click).count();
    assert_eq!(click_ops, 1, "only the second click was ever sent to the device; the third never was");
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::RoundAborted).count(), 1, "the round aborted at estop");
    assert_eq!(snapshot.iter().filter(|e| e.kind == EventKind::Estop).count(), 1);
    assert!(rig.host.llm_rounds().is_empty());
    rig.device.hold_acts(false);
    rig.device.start_acts();
    for _ in 0..4 {
        rig.step();
    }
    assert_eq!(rig.device.acts().len(), 2, "nothing is replayed after estop");
    assert_eq!(rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 1);
    assert!(rig.device.estops().len() == 1);
}

fn collect_actions_text(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) if text.starts_with("Actions: [") => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_actions_text(item, out);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_actions_text(value, out);
            }
        }
        _ => {}
    }
}

/// Every Actions menu block of a request, joined with ` | `. W5 renders each
/// Tools block as its own text item, so static symbols and macro bindings are
/// separate exact menus; joining lets tests assert the complete label text
/// (including the absence of `A=A=...`).
fn actions_menu(request: &ModelRequest) -> String {
    let mut menus = Vec::new();
    // Only the newest user message describes this round's menu; earlier
    // history items carry their own historical menus.
    for item in request.input.iter().rev() {
        collect_actions_text(item, &mut menus);
        if !menus.is_empty() {
            break;
        }
    }
    assert!(!menus.is_empty(), "request has no Actions menu: {:?}", request.input);
    menus.join(" | ")
}

fn manual_actions_menu(rig: &ManualRig, index: usize) -> String {
    let requests = rig.requests();
    let request = requests.get(index).unwrap_or_else(|| panic!("request {index} was sent: {}", requests.len()));
    actions_menu(request)
}


#[test]
fn w32_kernel_program_signal_step_twice_reports_both_round_statuses() {
    let define = args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"signal": {"to": "T3", "payload": {}}}]}),
    );
    let scripts = vec![
        vec![Step::Event(define), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
        vec![Step::Event(TransportEvent::TextDelta("A".to_owned())), Step::Event(done())],
    ];
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = Rig::new(symbols, scripts, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = model_trigger("r2", Protocol::Symbols, vec!["static_x"]);
    ring2.limits.max_fires = Some(2);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    let t2 = rig.register(1, Ring::Reactor, ring2);
    let mut kernel_trigger = program_trigger(u64::MAX, "capture", false);
    kernel_trigger.limits.max_fires = Some(20);
    kernel_trigger.lifecycle.renew_mode = RenewMode::Auto;
    let t3 = rig.register(2, Ring::Reactor, kernel_trigger);
    rig.host.harness_mut().allow(t2, t3, "signal").expect("T2 may signal T3");
    rig.fire("r1");
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()));
    for round in 1..=2 {
        rig.fire("r2");
        assert!(rig.until(|rig| rig.events("macro.finished").len() == round && rig.host.llm_rounds().is_empty()), "round {round}: refused={:?}", rig.refused());
        rig.step();
    }
    let program_finished = rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::ProgramFinished).map(|e| e.data).collect::<Vec<_>>();
    eprintln!("PROGRAM_FINISHED={program_finished:?}");
    assert_eq!(rig.events("macro.finished").len(), 2);
    assert!(rig.events("macro.finished").iter().all(|e| e.data["kind"] == "returned"), "{:?}", rig.events("macro.finished"));
    assert!(program_finished.len() >= 2);
    assert!(program_finished.iter().take(2).all(|d| d["status"] == "Success"), "{program_finished:?}");
}

#[test]
fn target_output_symbols_show_and_execute_only_the_allowed_fill_form() {
    let symbols = symbols_config(vec![
        ("item", "i", "item input", json!({"fill_object":{"object":3,"text":"item"}})),
        ("point", "p", "point input", json!({"fill_at":{"x":10,"y":20,"text":"point"}})),
        ("key", "k", "hold key", json!({"hold_key":{"code":16}})),
    ]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut config = symbols_trigger("r", vec!["item", "point", "key"]);
    config.output.actions = vec!["fill_at".to_owned(), "key_down".to_owned()];
    rig.register(0, Ring::Reactor, config);
    rig.fire("r");
    assert!(rig.until(|r| r.host.llm_rounds().len() == 1));
    assert_eq!(manual_actions_menu(&rig, 0), "Actions: [p=point input]");
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("ikp".to_owned())));
    assert!(sink.send(done()));
    assert!(rig.until(|r| r.host.llm_rounds().is_empty() && r.host.rounds().is_empty()));
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert_eq!(acts[0].text.as_deref(), Some("point"));
    assert_eq!(rig.refused().len(), 2);
}

#[test]
fn static_drag_symbols_preserve_the_source_and_drop_point() {
    for (action, object) in [
        (json!({"drag":{"from_x":1,"from_y":2,"to_x":3,"to_y":4}}), None),
        (json!({"drag_object":{"object":7,"to_x":3,"to_y":4}}), Some(7)),
    ] {
        let symbols = symbols_config(vec![("move_item", "d", "drag item", action)]);
        let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
        rig.register(0, Ring::Reactor, symbols_trigger("r", vec!["move_item"]));
        rig.fire("r");
        assert!(rig.until(|r| r.host.llm_rounds().len() == 1));
        let sink = rig.transport.sink(0);
        assert!(sink.send(TransportEvent::TextDelta("d".to_owned())));
        assert!(rig.until(|r| !r.device.acts().is_empty()));
        assert_eq!(rig.host.llm_rounds().len(), 1, "dispatch before stream end");
        assert!(sink.send(done()));
        assert!(rig.until(|r| r.host.llm_rounds().is_empty() && r.host.rounds().is_empty()));
        let acts = rig.device.acts();
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Drag);
        assert_eq!(acts[0].object_id, object);
        assert_eq!(acts[0].from.map(|p| (p.x, p.y)), object.is_none().then_some((1.0, 2.0)));
        assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((3.0, 4.0)));
    }
}

#[test]
fn w31_unmappable_static_symbols_are_rejected_before_any_request() {
    let raw = r#"{"symbols":[{"name":"release","code":"d","label":"release button","action":{"button_up":{"button":"left"}}}]}"#;
    let config = HostConfig::from_json_str(raw).expect("the shape is a valid action");
    let errors = config.resolve(0).expect_err("an unmappable static action is rejected semantically");
    assert!(
        errors.iter().any(|error| error.path == "symbols[0].action"
            && format!("{errors:?}").contains("no host effect mapping")),
        "the config names the bad action path: {errors:?}"
    );
    let release = HCfgSymbol {
        name: "release".to_owned(),
        code: "d".to_owned(),
        label: "release button".to_owned(),
        action: json!({"button_up": {"button": "left"}}),
    };
    let mut rig = ManualRig::new(vec![release], ProgramRegistry::new());
    let error = rig
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(symbols_trigger("r", vec!["release"])),
            rig.now,
        )
        .expect_err("registration refuses the unmappable symbol");
    assert!(
        matches!(&error, RegisterError::Binding(BindError::UnsupportedAction(name)) if name == "release"),
        "specific registration error: {error:?}"
    );
    rig.fire("r");
    for _ in 0..8 {
        rig.step();
    }
    assert!(rig.requests().is_empty(), "no model request is sent for a refused symbol table");
    assert!(rig.host.llm_rounds().is_empty());
    assert!(rig.device.acts().is_empty());
}

#[test]
fn w32_publisher_without_required_rights_is_refused_but_a_qualified_publisher_succeeds() {
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    // Negative: T1 lacks HID, so it cannot publish a click macro for T2 to run.
    let mut rig = ManualRig::new(symbols.clone(), ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    let t1 = rig.register_with_rights(
        0,
        Ring::Supervisor,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT,
        ring1,
    );
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    let t2 = rig.register_with_rights(1, Ring::Reactor, Rights::ALL, ring2);
    assert!(!rig.host.kernel().permits(t1, Rights::HID));
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 11, "y": 22}}]}),
    )));
    assert!(sink1.send(done()));
    assert!(
        rig.until(|rig| rig.host.llm_rounds().is_empty() && !rig.refused().is_empty()),
        "publisher refusal is reported"
    );
    let reason = rig.refused()[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        reason.contains("publisher lacks") && reason.contains("hid"),
        "the refusal names the publisher and missing right: {reason}"
    );
    assert!(rig.events("macro.published").is_empty());
    assert!(rig.events("macro.granted").is_empty());
    assert!(rig.events("macro.finished").is_empty());
    assert_eq!(rig.host.macro_runner().registry().len(), 0);
    assert!(rig.host.macro_bindings(t2).is_empty());
    // T2 still runs its own model round; the menu was never changed.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click]");
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    assert!(rig.device.acts().is_empty(), "no click was executed through T2");
    assert!(rig.events("macro.finished").is_empty());

    // Positive: a publisher holding HID may publish the same macro; T2 runs it.
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    let t1 = rig.register_with_rights(
        0,
        Ring::Supervisor,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::HID,
        ring1,
    );
    assert!(rig.host.kernel().permits(t1, Rights::HID));
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register_with_rights(1, Ring::Reactor, Rights::ALL, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 11, "y": 22}}]}),
    )));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "legal publish: {:?}", rig.refused());
    assert!(rig.refused().is_empty());
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click] | Actions: [A=T2.A]");
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("A".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "macro ran: {:?}", rig.refused());
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((11.0, 22.0)));
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
}

#[test]
fn w33_data_scope_blocks_program_and_model_before_they_execute() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = macros_registry(log.clone());
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = ManualRig::new(symbols.clone(), registry);
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    rig.register(2, Ring::Reactor, program_trigger(41, "scan", true));
    let steps = json!([
        {"id": "s0", "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "scan", "args": [1]}},
        {"id": "ret", "after": ["s0"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def = rich_macro(
        "scope_prog",
        1,
        steps,
        "bool",
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://other.test"], "denied_origins": [], "read_only": true, "max_bytes": 1}),
    );
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(rich_trigger_define(def)));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()), "scope macro publishes: {:?}", rig.refused());
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "scope program settled: {:?}", rig.refused());
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    let detail = finished.data["steps"].to_string();
    assert!(detail.contains("data scope"), "the program step was refused by scope: {detail}");
    assert!(log.lock().unwrap().is_empty(), "the program body never ran: {:?}", log.lock().unwrap());
    assert!(rig.device.acts().is_empty());
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));

    // Model sub-step: forbidden scope refuses before any model request is sent.
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register(1, Ring::Reactor, ring2);
    let steps = json!([
        {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"},
         "body": {"kind": "model", "prompt": "read the secret", "effort": "low", "tools": [], "inputs": []}},
        {"id": "ret", "after": ["ask"], "rights": [], "body": {"kind": "return", "value": {"$step": "ask"}}}
    ]);
    let def = rich_macro(
        "scope_model",
        1,
        steps,
        "text",
        json!(["inference"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": ["forbidden"], "origins": ["https://other.test"], "denied_origins": [], "read_only": true, "max_bytes": 1}),
    );
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(rich_trigger_define(def)));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()));
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1));
    let finished = &rig.events("macro.finished")[0];
    assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
    assert!(finished.data["steps"].to_string().contains("data scope"), "{}", finished.data);
    assert_eq!(rig.requests().len(), 2, "no model sub-request was sent");
    assert_eq!(rig.host.macro_model_requests(), 0);
    assert!(rig.events("macro.model.request").is_empty());
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
}

#[test]
fn w33_scope_services_max_bytes_and_caller_scope_are_enforced() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = macros_registry(log.clone());
    let symbols = symbols_config(vec![
        (
            "static_x",
            "x",
            "static click",
            json!({"click": {"x": 1, "y": 1}}),
        ),
        (
            "hud_note",
            "y",
            "hud note",
            json!({"display": {"text": "hud"}}),
        ),
    ]);
    let mut rig = ManualRig::new(symbols, registry);
    let mut ring1 = model_trigger("r1a", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring1b = model_trigger("r1b", Protocol::Functions, vec![]);
    ring1b.limits.max_fires = Some(1);
    rig.register(3, Ring::Supervisor, ring1b);
    let mut ring1c = model_trigger("r1c", Protocol::Functions, vec![]);
    ring1c.limits.max_fires = Some(1);
    rig.register(4, Ring::Supervisor, ring1c);
    let mut ring2 = symbols_trigger("r2", vec!["static_x", "hud_note"]);
    ring2.limits.max_fires = Some(20);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    let t2 = rig.register(1, Ring::Reactor, ring2);
    rig.register(2, Ring::Reactor, program_trigger(41, "scan", true));
    let steps = json!([
        {"id": "s0", "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "scan", "args": [1]}},
        {"id": "ret", "after": ["s0"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let mut next_request = 0usize;
    // 1. services whitelist does not name the program being called.
    let def = rich_macro(
        "scope_service",
        1,
        steps.clone(),
        "bool",
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": ["forbidden"], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    rig.fire("r1a");
    next_request += 1;
    assert!(rig.until(|rig| rig.requests().len() == next_request));
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(rich_trigger_define(def))); assert!(sink.send(done())); }
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()), "service-scope macro: {:?}", rig.refused());
    rig.fire("r2");
    next_request += 1;
    assert!(rig.until(|rig| rig.requests().len() == next_request));
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(TransportEvent::TextDelta("My".to_owned()))); }
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1));
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "failed");
    assert!(rig.events("macro.finished")[0].data["steps"].to_string().contains("service"), "{}", rig.events("macro.finished")[0].data);
    assert!(log.lock().unwrap().is_empty(), "program did not run outside services whitelist");
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(done())); }
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // 2. max_bytes rejects the outbound program payload before it is sent.
    let def = rich_macro(
        "scope_bytes",
        1,
        steps.clone(),
        "bool",
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false, "max_bytes": 1}),
    );
    rig.fire("r1b");
    next_request += 1;
    assert!(rig.until(|rig| rig.requests().len() == next_request));
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(rich_trigger_define(def))); assert!(sink.send(done())); }
    assert!(rig.until(|rig| rig.events("macro.published").len() == 2 && rig.host.llm_rounds().is_empty()));
    rig.fire("r2");
    next_request += 1;
    assert!(rig.until(|rig| rig.requests().len() == next_request));
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(TransportEvent::TextDelta("My".to_owned()))); }
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 2));
    assert_eq!(rig.events("macro.finished")[1].data["kind"], "failed");
    assert!(rig.events("macro.finished")[1].data["steps"].to_string().contains("max_bytes"), "{}", rig.events("macro.finished")[1].data);
    assert!(log.lock().unwrap().is_empty(), "program did not run over max_bytes");
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(done())); }
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // 3. Caller ACL scope intersects services, origins and read_only.
    let def = rich_macro(
        "scope_caller",
        1,
        steps,
        "bool",
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": ["41"], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    rig.fire("r1c");
    next_request += 1;
    assert!(rig.until(|rig| rig.requests().len() == next_request));
    { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(rich_trigger_define(def))); assert!(sink.send(done())); }
    assert!(rig.until(|rig| rig.events("macro.published").len() == 3 && rig.host.llm_rounds().is_empty()));
    let scopes = [
        (DataScope { services: vec!["other".to_owned()], origins: vec!["https://example.com".to_owned()], denied_origins: vec![], read_only: false, max_bytes: None }, false),
        (DataScope { services: vec!["41".to_owned()], origins: vec!["https://other.test".to_owned()], denied_origins: vec![], read_only: false, max_bytes: None }, false),
        (DataScope { services: vec!["41".to_owned()], origins: vec!["https://example.com".to_owned()], denied_origins: vec![], read_only: true, max_bytes: None }, false),
        (DataScope { services: vec!["41".to_owned()], origins: vec!["https://example.com".to_owned()], denied_origins: vec![], read_only: false, max_bytes: Some(10_000) }, true),
    ];
    for (index, (scope, allowed)) in scopes.into_iter().enumerate() {
        assert!(rig.host.set_caller_scope(t2, Some(scope)));
        rig.fire("r2");
        next_request += 1;
        assert!(rig.until(|rig| rig.requests().len() == next_request));
        { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(TransportEvent::TextDelta("My".to_owned()))); }
        let finished_count = 3 + index;
        assert!(rig.until(|rig| rig.events("macro.finished").len() == finished_count), "caller scope case {index}: {:?}", rig.refused());
        let finished = &rig.events("macro.finished")[finished_count - 1];
        if allowed {
            assert_eq!(finished.data["kind"], "returned", "{}", finished.data);
        } else {
            assert_eq!(finished.data["kind"], "failed", "{}", finished.data);
        }
        let expected_log = if allowed { 1 } else { 0 };
        assert_eq!(log.lock().unwrap().len(), expected_log, "caller scope case {index}: log={:?}", log.lock().unwrap());
        { let sink = rig.transport.sink(next_request - 1); assert!(sink.send(done())); }
        assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    }
}

#[test]
fn w31_dynamic_bind_conflict_is_refused_and_the_static_recipe_survives() {
    let symbols = symbols_config(vec![(
        "static_a",
        "A",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = symbols_trigger("r2", vec!["static_a"]);
    ring2.limits.max_fires = Some(1);
    let t2 = rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(args_done(
        "d1",
        "define",
        json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 9, "y": 9}}]}),
    )));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && !rig.refused().is_empty()));
    let reason = rig.refused()[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("symbol `A`") && reason.contains("bound more than once"), "conflict reason: {reason}");
    assert!(rig.events("macro.published").is_empty());
    assert!(rig.events("macro.granted").is_empty());
    assert_eq!(rig.host.macro_runner().registry().len(), 0, "nothing was published on a refused binding");
    assert!(rig.host.macro_bindings(t2).is_empty());
    // The static recipe is untouched: T2 still runs and its own static A works.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [A=static click]");
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("A".to_owned())));
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()), "T2 round finished: {:?}", rig.refused());
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((1.0, 1.0)));
    assert!(rig.events("macro.finished").is_empty());
    assert!(rig.host.bus().snapshot(0).iter().all(|event| event.kind != EventKind::RoundAborted));
}

#[test]
fn w33_rich_bind_without_grant_auto_grants_and_unadvertises_revoked_grant() {
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let steps = json!([
        {"id": "c", "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": 5, "y": 5}, "resources": ["hid"], "high_risk": false}},
        {"id": "ret", "after": ["c"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let mut spec = rich_macro(
        "nogrant",
        1,
        steps,
        "bool",
        json!(["hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    spec.as_object_mut().unwrap().remove("grant");
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(3);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    let t2 = rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink1 = rig.transport.sink(0);
    assert!(sink1.send(rich_trigger_define(spec)));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "bind is published: {:?}", rig.refused());
    assert!(rig.refused().is_empty());
    assert_eq!(rig.events("macro.published")[0].data["grants"], json!(["T2"]), "bind automatically grants use to T2");
    assert_eq!(rig.events("macro.granted").len(), 1);
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click] | Actions: [M=nogrant v1]");
    let sink2 = rig.transport.sink(1);
    assert!(sink2.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "bound character is callable: {:?}", rig.refused());
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert_eq!(rig.device.acts().len(), 1);
    assert_eq!(rig.device.acts()[0].at.map(|p| (p.x, p.y)), Some((5.0, 5.0)));
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // Revoke the use grant: the next round no longer advertises the dead character.
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "nogrant", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 holds the auto-granted use grant");
    rig.host.macro_runner_mut().revoke(None, grant.id).expect("host revokes use");
    rig.step();
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 3));
    assert_eq!(manual_actions_menu(&rig, 2), "Actions: [x=static click]", "a revoked grant is not advertised");
    let sink3 = rig.transport.sink(2);
    assert!(sink3.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1, "no further effect ran");
}

#[test]
fn w33_withdrawn_approval_stops_published_high_risk_version_and_never_replays() {
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let steps = json!([
        {"id": "type", "rights": ["hid"], "body": {"kind": "effect", "op": "fill_at", "args": {"x": 10, "y": 20, "text": "typed"}, "resources": ["hid"], "high_risk": false}},
        {"id": "ret", "after": ["type"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def = rich_macro(
        "opsfill",
        1,
        steps,
        "bool",
        json!(["hid"]),
        json!({"actions": ["fill_at"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": true}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring0 = model_trigger("r0", Protocol::Functions, vec![]);
    ring0.limits.max_fires = Some(1);
    let t0 = rig.register(0, Ring::System, ring0);
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(10);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(1, Ring::Reactor, ring2);
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), true));
    rig.fire("r0");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink0 = rig.transport.sink(0);
    assert!(sink0.send(rich_trigger_define(def)));
    assert!(sink0.send(done()));
    assert!(rig.until(|rig| rig.events("macro.published").len() == 1 && rig.host.llm_rounds().is_empty()), "approved high-risk publish: {:?}", rig.refused());
    // First invocation executes its high-risk effect once.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    let sink1 = rig.transport.sink(1);
    assert!(sink1.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "first invocation: {:?}", rig.refused());
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned", "{}", rig.events("macro.finished")[0].data);
    assert_eq!(rig.device.acts().len(), 1, "approved high-risk effect ran once");
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // Open a round while approval is still live, then withdraw approval.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 3));
    assert_eq!(manual_actions_menu(&rig, 2), "Actions: [x=static click] | Actions: [M=opsfill v1]");
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), false));
    let sink2 = rig.transport.sink(2);
    assert!(sink2.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.refused().iter().any(|event| event.data["reason"].as_str().is_some_and(|reason| reason.contains("revoked") || reason.contains("ApprovalRevoked")))), "new invocation refused after withdrawal: {:?}", rig.refused());
    assert_eq!(rig.events("macro.finished").len(), 1, "the revoked invocation never executes");
    assert_eq!(rig.device.acts().len(), 1, "already executed effect is not replayed");
    assert_eq!(rig.events("macro.published").len(), 1);
    assert!(rig.host.macro_runner().get("opsfill", 1).is_some_and(|entry| entry.is_approval_revoked()));
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // A new round no longer advertises the revoked high-risk version.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 4));
    assert_eq!(manual_actions_menu(&rig, 3), "Actions: [x=static click]");
    let sink3 = rig.transport.sink(3);
    assert!(sink3.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    // Re-adding the approver authorizes future publications, not this revoked version.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t0), true));
    rig.step();
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 5));
    assert_eq!(manual_actions_menu(&rig, 4), "Actions: [x=static click]");
    let sink4 = rig.transport.sink(4);
    assert!(sink4.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1, "no replay after revocation or re-approval");
}

#[test]
fn w3_r1a_menu_follows_installed_macro_handler_ring_and_protocol() {
    use hyperreactor_kernel::host::assembly::{DEFINE_LEGACY_EXAMPLE, DEFINE_RICH_EXAMPLE};
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let _t0 = rig.register_with_rights(0, Ring::System, Rights::ALL, model_trigger("r0", Protocol::Functions, vec![]));
    // A Ring 1 publisher is offered define even while it lacks HID: the publish
    // request still reaches the live-rights refusal (strict W9.2 case).
    let _t1 = rig.register_with_rights(1, Ring::Supervisor, Rights::FIRE | Rights::RENEW | Rights::COMMIT, model_trigger("r1", Protocol::Functions, vec![]));
    let _t2 = rig.register_with_rights(2, Ring::Reactor, Rights::ALL, model_trigger("r2", Protocol::Functions, vec![]));
    let _t2s = rig.register_with_rights(3, Ring::Reactor, Rights::ALL, symbols_trigger("r2s", vec!["static_x"]));
    for channel in ["r0", "r1", "r2", "r2s"] {
        rig.fire(channel);
    }
    assert!(rig.until(|rig| rig.requests().len() == 4), "one request per Trigger: {}", rig.requests().len());
    let requests = rig.requests();
    let names = |request: &ModelRequest| -> Vec<String> {
        request.tools.as_deref().unwrap_or(&[]).iter().filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
    };
    for index in [0usize, 1] {
        let n = names(&requests[index]);
        assert!(n.contains(&"define".to_owned()), "publisher Ring {index} sees define: {n:?}");
        assert!(!n.contains(&"macro".to_owned()), "no use grant yet, so no macro tool: {n:?}");
        let define = requests[index].tools.as_ref().unwrap().iter().find(|tool| tool["name"] == "define").expect("define schema");
        let description = define["description"].as_str().unwrap_or_default();
        assert!(description.contains(DEFINE_LEGACY_EXAMPLE), "legacy example in the define description: {description}");
        assert!(description.contains("steps"), "{description}");
        let props = &define["parameters"]["properties"];
        assert!(props["steps"]["description"].as_str().unwrap_or_default().contains("click"), "{}", props["steps"]);
        assert_eq!(props["steps"]["examples"][0][0]["click"]["x"], json!(10));
        assert!(props["macro"]["description"].as_str().unwrap_or_default().contains(DEFINE_RICH_EXAMPLE), "{}", props["macro"]);
        assert!(props["bind"]["description"].as_str().unwrap_or_default().contains("T2"), "{}", props["bind"]);
    }
    let r2 = names(&requests[2]);
    assert!(!r2.contains(&"define".to_owned()), "Ring 2 never gets the publisher tool: {r2:?}");
    assert!(!r2.contains(&"macro".to_owned()), "Ring 2 has no use grant: {r2:?}");
    assert!(r2.contains(&"tg".to_owned()), "Ring 2 keeps its base menu: {r2:?}");
    // Symbols is a text protocol: no function catalog and no tool_choice none payload.
    assert!(requests[3].tools.is_none(), "Symbols request carries no function tools: {:?}", requests[3].tools);
    assert!(requests[3].tool_choice.is_none(), "no tool_choice without tools: {:?}", requests[3].tool_choice);
    assert!(manual_actions_menu(&rig, 3).contains("x=static click"), "Symbols keeps its character menu: {}", manual_actions_menu(&rig, 3));
    // The documented rich example is a real MacroDef, not just a string.
    let rich: Value = serde_json::from_str(DEFINE_RICH_EXAMPLE).unwrap();
    let def: hyperreactor_kernel::macros::MacroDef = serde_json::from_value(rich["macro"].clone()).expect("rich define example is a MacroDef");
    assert_eq!(def.id, "click_t2");
    assert_eq!(rich["bind"]["target"], json!("T2"));
    assert_eq!(rich["grant"], json!(["T2"]));
    let legacy: Value = serde_json::from_str(DEFINE_LEGACY_EXAMPLE).unwrap();
    assert_eq!(legacy["steps"][0]["click"]["x"], json!(10));
    for index in 0..4 {
        let _ = rig.transport.sink(index).send(done());
    }
}

#[test]
fn program_call_result_failure_cannot_authorize_a_dependent_action() {
    for route in ["call", "program"] {
        check_program_call_result(route, Err("worker failure detail".into()), None);
    }
}

#[test]
fn program_call_result_distinguishes_silence_from_an_explicit_null_reply() {
    check_program_call_result("call", Ok(()), None);
    check_program_call_result("program", Ok(()), Some(Value::Null));
    check_program_call_result(
        "call",
        Err("later failure".into()),
        Some(json!({"early":true})),
    );
}

#[test]
fn program_call_result_with_device_shaped_json_is_still_an_ordinary_value() {
    check_program_call_result(
        "call",
        Ok(()),
        Some(json!({"status":"uncertain","error":"user supplied"})),
    );
}

#[test]
fn program_call_result_wakes_the_caller_when_the_reply_channel_closes() {
    for result in [Ok(()), Err("failed".to_owned())] {
        let (release, rx) = std::sync::mpsc::channel();
        let gate = Mutex::new(rx);
        let (mut rig, sink) = start_program_call(
            "call",
            Arc::new(move |_| {
                gate.lock().unwrap().recv_timeout(BOUND).unwrap();
                result.clone()
            }),
        );
        assert!(rig.until(|r| {
            r.host
                .bus()
                .snapshot(0)
                .iter()
                .any(|event| event.kind == EventKind::ProgramStarted)
        }));
        let stop = rig.host.stop_handle();
        let mut seen = stop.generation();
        release.send(()).unwrap();
        // Host::run observes this generation before stepping. A worker wake
        // alone is already consumed by the step that drops the reply sender.
        let limit = Instant::now() + BOUND;
        while program_finishes(&rig).is_empty() {
            assert!(Instant::now() < limit, "worker did not finish");
            stop.wait(Some(limit.saturating_duration_since(Instant::now())), seen);
            assert_ne!(seen, stop.generation(), "no wake for the worker");
            seen = stop.generation();
            rig.step();
        }
        assert_eq!(program_finishes(&rig).len(), 1);
        if !rig.host.llm_rounds()[0].pending_calls.is_empty() {
            assert!(
                stop.generation() != seen
                    || rig.host.next_wake_us().is_some_and(|at| at <= rig.now),
                "the host would sleep with the disconnected reply pending: {:?}",
                rig.host.next_wake_us()
            );
            rig.step();
        }
        let caller = &rig.host.llm_rounds()[0];
        assert!(caller.pending_calls.is_empty());
        assert_eq!(caller.outcomes.get(&1), Some(&false));
        assert!(sink.send(done()));
        assert!(rig.until(|r| r.host.rounds().is_empty()));
    }
}

fn program_finishes(rig: &ManualRig) -> Vec<ObsEvent> {
    rig.host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::ProgramFinished)
        .collect()
}

fn start_program_call(
    route: &str,
    body: hyperreactor_kernel::host::program::ProgramFn,
) -> (ManualRig, EventSink) {
    let mut registry = ProgramRegistry::new();
    assert!(
        registry.install(ProgramSpec::new(41, limits()).entry(EntrySpec {
            name: "scan".into(),
            access: Access::Exclusive,
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        }))
    );
    let mut rig = ManualRig::new(vec![], registry);
    let parent = rig.register(
        0,
        Ring::System,
        functions_trigger("parent", vec![route, "speak"]),
    );
    let child = rig.register(1, Ring::Reactor, program_trigger(41, "scan", true));
    rig.host
        .harness_mut()
        .allow(parent, child, "signal")
        .unwrap();
    rig.fire("parent");
    assert!(rig.until(|r| r.requests().len() == 1));
    let sink = rig.transport.sink(0);
    let args = if route == "call" {
        json!({"to":"T2","args":{}})
    } else {
        json!({"program":"41","function":"scan","args":[]})
    };
    assert!(sink.send(args_done("scan", route, args)));
    (rig, sink)
}

fn check_program_call_result(route: &str, result: Result<(), String>, reply: Option<Value>) {
    let answer = reply.clone();
    let failed = result.is_err();
    let (mut rig, sink) = start_program_call(
        route,
        Arc::new(move |ctx| {
            if let Some(answer) = answer.clone() {
                ctx.reply(answer);
            }
            result.clone()
        }),
    );
    assert!(sink.send(args_done(
        "dependent",
        "speak",
        json!({"text":"after scan","after":[1]})
    )));
    assert!(
        rig.until(|r| !program_finishes(r).is_empty()
            && (r.host.llm_rounds()[0].refused.contains(&2) || !r.spoken().is_empty())),
        "{route} {:?}",
        rig.refused()
    );
    let finished = program_finishes(&rig);
    assert_eq!(finished.len(), 1);
    assert_eq!(
        finished[0].data["status"],
        if failed { "failed" } else { "finished" }
    );
    let round = &rig.host.llm_rounds()[0];
    assert!(round.pending_calls.is_empty());
    assert_eq!(
        round.outcomes.get(&1),
        Some(&reply.is_some()),
        "{route} failed={failed} spoken={:?}",
        rig.spoken()
    );
    let receipts: Vec<_> = round
        .output
        .iter()
        .filter(|v| v["type"] == "function_call_output" && v["call_id"] == "scan")
        .collect();
    assert_eq!(receipts.len(), 1);
    let value: Value = serde_json::from_str(receipts[0]["output"].as_str().unwrap()).unwrap();
    if let Some(reply) = reply {
        assert!(!round.refused.contains(&2));
        assert_eq!(value, reply);
        assert_eq!(rig.spoken(), ["after scan"]);
    } else {
        assert_eq!(round.outcomes.get(&2), Some(&false));
        assert!(value["error"].is_string(), "{value}");
        assert!(!value.to_string().contains("worker failure detail"));
        assert!(rig.spoken().is_empty());
    }
    assert!(sink.send(done()));
    assert!(rig.until(|r| r.host.llm_rounds().is_empty() && r.host.rounds().is_empty()));
}

#[test]
fn model_call_wake_uses_the_deadline_before_and_after_stream_completion() {
    for (complete, barrier) in [(false, false), (true, false), (true, true)] {
        let (mut rig, parent, caller) = start_model_call(100);
        if barrier {
            assert!(caller.send(args_done("wait", "wait", json!({"ms":1}))));
            assert!(caller.send(args_done("after", "speak", json!({"text":"settled"}))));
        }
        if complete {
            assert!(caller.send(args_done("renew", "renew", json!({}))));
            assert!(caller.send(done()));
        }
        rig.step();
        let deadline = rig
            .host
            .llm_rounds()
            .iter()
            .find(|r| r.source == parent)
            .and_then(|r| r.pending_calls.first())
            .and_then(|call| call.deadline);
        assert_eq!(
            deadline,
            Some(rig.now + 100 * MS),
            "refused {:?}",
            rig.refused()
        );
        let deadline = deadline.unwrap();
        let callee = rig.transport.sink(1);
        for _ in 0..4 {
            rig.step();
        }
        assert_eq!(
            rig.host.next_wake_us(),
            Some(deadline),
            "completed={complete}"
        );
        rig.now = deadline - 1;
        rig.host.step(rig.now);
        assert!(rig.refused().is_empty());
        assert!(rig.spoken().is_empty());
        assert_eq!(rig.host.next_wake_us(), Some(deadline));
        rig.now = deadline;
        rig.host.step(rig.now);
        let refused = rig.refused();
        assert_eq!(refused.len(), 1, "completed={complete} {refused:?}");
        assert!(
            refused[0].data["reason"]
                .as_str()
                .unwrap()
                .contains("did not answer in time")
        );
        if !complete {
            assert!(caller.send(args_done("renew", "renew", json!({}))));
            assert!(caller.send(done()));
        }
        assert!(callee.send(args_done("late", "reply", json!({"value":"late"}))));
        assert!(callee.send(args_done("continue", "renew", json!({}))));
        assert!(callee.send(done()));
        assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
        assert_eq!(
            rig.refused()
                .iter()
                .filter(|event| event.data["op"] == "call")
                .count(),
            1
        );
        assert_eq!(rig.spoken().len(), usize::from(barrier));
    }
}

#[test]
fn model_call_wake_is_idle_without_a_timeout_and_forgets_an_answered_call() {
    for timeout_ms in [0, 100] {
        let (mut rig, parent, caller) = start_model_call(timeout_ms);
        rig.step();
        let callee = rig.transport.sink(1);
        let at = rig.now + 100 * MS;
        let idle = 3_600_000_000; // Only the Trigger lifetime remains.
        assert_eq!(
            rig.host.next_wake_us(),
            Some(if timeout_ms == 0 { idle } else { at })
        );
        assert!(callee.send(args_done("ok", "reply", json!({"value":1}))));
        rig.step();
        let round = rig
            .host
            .llm_rounds()
            .iter()
            .find(|r| r.source == parent)
            .unwrap();
        assert!(round.pending_calls.is_empty());
        assert_eq!(rig.host.next_wake_us(), Some(idle));
        rig.now = at;
        rig.host.step(at);
        assert!(rig.refused().is_empty());
        for sink in [caller, callee] {
            assert!(sink.send(args_done("keep", "renew", json!({}))));
            assert!(sink.send(done()));
        }
        assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
        assert!(rig.refused().is_empty());
    }
}

#[test]
fn model_call_wake_tracks_the_earliest_outstanding_reply() {
    let (mut rig, parent, caller) = start_model_call(100);
    register_model_callee(&mut rig, parent, 2);
    rig.step();
    let first = rig.transport.sink(1);
    let first_due = rig.now + 100 * MS;
    rig.now += 20 * MS;
    assert!(caller.send(args_done("second", "call", json!({"to":"T3","args":{}}))));
    rig.step();
    let second = rig.transport.sink(2);
    let second_due = rig.now + 100 * MS;
    assert_eq!(rig.host.next_wake_us(), Some(first_due));
    assert!(first.send(args_done("ok", "reply", json!({"value":1}))));
    rig.step();
    assert_eq!(rig.host.next_wake_us(), Some(second_due));
    rig.now = first_due;
    rig.host.step(rig.now);
    assert!(rig.refused().is_empty());
    assert_eq!(rig.host.next_wake_us(), Some(second_due));
    rig.now = second_due;
    rig.host.step(rig.now);
    assert_eq!(rig.refused().len(), 1);
    assert_eq!(rig.refused()[0].data["seq"], 2);
    for sink in [first, second, caller] {
        assert!(sink.send(args_done("keep", "renew", json!({}))));
        assert!(sink.send(done()));
    }
    assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
}

fn start_model_call(timeout_ms: u64) -> (ManualRig, Handle, EventSink) {
    let mut rig = ManualRig::with_call_timeout(vec![], ProgramRegistry::new(), timeout_ms);
    let parent = rig.register(
        0,
        Ring::System,
        model_trigger("parent", Protocol::Functions, vec!["call", "speak"]),
    );
    register_model_callee(&mut rig, parent, 1);
    rig.fire("parent");
    assert!(rig.until(|r| r.requests().len() == 1));
    let caller = rig.transport.sink(0);
    assert!(caller.send(args_done("query", "call", json!({"to":"T2","args":{}}))));
    (rig, parent, caller)
}

fn register_model_callee(rig: &mut ManualRig, parent: Handle, slot: usize) {
    let mut child = model_trigger("unused", Protocol::Functions, vec!["reply"]);
    child.source.kind = SourceKind::Signal;
    child.source.external = None;
    child.source.signal = Some(SignalSpec { name: "*".into() });
    child.source.call_only = Some(true);
    let target = rig.register(slot, Ring::Reactor, child);
    rig.host
        .harness_mut()
        .allow(parent, target, "signal")
        .unwrap();
}

#[test]
fn control_function_receipts_keep_refused_outcomes_false() {
    let mut rig = ManualRig::new(vec![], ProgramRegistry::new());
    let mut config = model_trigger("caller", Protocol::Functions, vec!["speak"]);
    config.output.free_text = false;
    config.output.lifecycle = vec!["pause".into()];
    config.lifecycle.renew_mode = RenewMode::Auto;
    rig.register(0, Ring::System, config);
    rig.fire("caller");
    assert!(rig.until(|r| r.requests().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("hidden", "text", json!({"text":"hidden"}))));
    assert!(sink.send(args_done("no", "renew", json!({}))));
    assert!(sink.send(args_done(
        "dependent",
        "speak",
        json!({"text":"blocked","after":[2]})
    )));
    assert!(rig.until(|r| r.refused().len() == 3));
    let round = &rig.host.llm_rounds()[0];
    assert!(!round.renew);
    for seq in 1..=3 {
        assert!(round.refused.contains(&seq));
        assert_eq!(round.outcomes.get(&seq), Some(&false));
    }
    assert!(sink.send(done()));
    assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
    assert!(rig.spoken().is_empty());
}

#[test]
fn model_wait_barrier_holds_for_a_running_macro_before_stream_completion() {
    use hyperreactor_kernel::host::assembly::DEFINE_RICH_EXAMPLE;
    let mut rig = ManualRig::new(vec![], ProgramRegistry::new());
    let trigger = rig.register(
        1,
        Ring::Reactor,
        model_trigger("caller", Protocol::Functions, vec!["speak"]),
    );
    let rich: Value = serde_json::from_str(DEFINE_RICH_EXAMPLE).unwrap();
    let def: hyperreactor_kernel::macros::MacroDef =
        serde_json::from_value(rich["macro"].clone()).unwrap();
    rig.host
        .macro_runner_mut()
        .publish_approved(def, rig.now)
        .unwrap();
    rig.host
        .macro_runner_mut()
        .grant(
            None,
            Principal::Trigger(trigger),
            "click_t2",
            1,
            Level::Use,
            rig.now,
        )
        .unwrap();
    rig.device.hold_acts(true);
    rig.fire("caller");
    assert!(rig.until(|r| r.requests().len() == 1));
    let sink = rig.transport.sink(0);
    assert!(sink.send(args_done("macro", "macro", json!({"id":"click_t2"}))));
    assert!(sink.send(args_done("wait", "wait", json!({"ms":1}))));
    assert!(sink.send(args_done("say", "speak", json!({"text":"finished"}))));
    assert!(rig.until(|r| r.device.held_tickets().len() == 1));
    for _ in 0..20 {
        rig.step();
    }
    assert!(rig.spoken().is_empty());
    assert!(
        rig.host
            .llm_rounds()
            .iter()
            .any(|round| round.barrier.is_some() && !round.pending_macros.is_empty())
    );
    let wait_receipts = |rig: &ManualRig| {
        rig.host.llm_rounds()[0]
            .output
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == "wait")
            .count()
    };
    assert_eq!(wait_receipts(&rig), 0);
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(|r| !r.spoken().is_empty()));
    assert_eq!(rig.spoken(), ["finished"]);
    assert_eq!(wait_receipts(&rig), 1);
    assert!(sink.send(args_done("renew", "renew", json!({}))));
    assert!(sink.send(done()));
    assert!(rig.until(|r| r.host.llm_rounds().is_empty()));
    assert_eq!(rig.requests().len(), 1);
    assert_eq!(rig.device.acts().len(), 1);
}

#[test]
fn functions_macro_reference_runs_the_pinned_version_and_rechecks_its_grant() {
    use hyperreactor_kernel::host::assembly::DEFINE_RICH_EXAMPLE;
    for (id, change, expected_x) in [
        ("click_t2", "", Some(30.0)),
        ("click_t2@1", "", Some(10.0)),
        ("click_t2@3", "", None),
        ("click_t2@1", "revoke", None),
        ("click_t2@1", "retire", None),
        ("click_t2", "revoke_latest", None),
    ] {
        let mut rig = ManualRig::new(vec![], ProgramRegistry::new());
        let mut config = model_trigger("caller", Protocol::Functions, vec![]);
        config.output.macros = vec!["click_t2".into()];
        let t2 = rig.register(1, Ring::Reactor, config);
        let mut rich: Value = serde_json::from_str(DEFINE_RICH_EXAMPLE).unwrap();
        let mut grants = vec![];
        for (version, x) in [(1, 10), (2, 30)] {
            rich["macro"]["version"] = json!(version);
            rich["macro"]["steps"][0]["body"]["args"]["x"] = json!(x);
            let def = serde_json::from_value(rich["macro"].clone()).unwrap();
            let runner = rig.host.macro_runner_mut();
            runner.publish_approved(def, rig.now).unwrap();
            grants.push(
                runner
                    .grant(
                        None,
                        Principal::Trigger(t2),
                        "click_t2",
                        version,
                        Level::Use,
                        rig.now,
                    )
                    .unwrap(),
            );
        }
        rig.fire("caller");
        assert!(rig.until(|r| r.requests().len() == 1));
        assert!(
            rig.requests()[0]
                .tools
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|tool| tool["name"] == "macro")
        );
        let runner = rig.host.macro_runner_mut();
        match change {
            "retire" => {
                runner.retire(None, "click_t2", 1, rig.now).unwrap();
            }
            "revoke" => {
                runner.revoke(None, grants[0]).unwrap();
            }
            "revoke_latest" => {
                runner.revoke(None, grants[1]).unwrap();
            }
            _ => {}
        }
        let sink = rig.transport.sink(0);
        assert!(sink.send(args_done("macro", "macro", json!({"id":id}))));
        assert!(sink.send(args_done("renew", "renew", json!({}))));
        assert!(sink.send(done()));
        assert!(rig.until(|r| r.host.llm_rounds().is_empty() || r.requests().len() > 1));
        assert_eq!(rig.requests().len(), 1, "{id} {change}");
        let acts = rig.device.acts();
        assert_eq!(
            acts.len(),
            usize::from(expected_x.is_some()),
            "{id} {change} {:?}",
            rig.refused()
        );
        assert_eq!(rig.events("macro.finished").len(), acts.len());
        if let Some(x) = expected_x {
            assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
            assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((x, 20.0)));
            assert!(rig.refused().is_empty());
        } else {
            assert_eq!(rig.refused().len(), 1, "{id} {change}");
        }
    }
}

#[test]
fn w3_r1a_macro_tool_is_advertised_only_while_a_live_use_grant_exists() {
    use hyperreactor_kernel::host::assembly::DEFINE_RICH_EXAMPLE;
    let mut rig = ManualRig::new(vec![], ProgramRegistry::new());
    let t2 = rig.register_with_rights(1, Ring::Reactor, Rights::ALL, model_trigger("tg", Protocol::Functions, vec![]));
    rig.fire("tg");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let names = |request: &ModelRequest| -> Vec<String> {
        request.tools.as_deref().unwrap_or(&[]).iter().filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
    };
    assert!(!names(&rig.requests()[0]).contains(&"macro".to_owned()), "no grant: macro is not advertised");
    let rich: Value = serde_json::from_str(DEFINE_RICH_EXAMPLE).unwrap();
    let def: hyperreactor_kernel::macros::MacroDef = serde_json::from_value(rich["macro"].clone()).unwrap();
    rig.host.macro_runner_mut().publish_approved(def, rig.now).expect("host publishes the example macro");
    let grant = rig.host.macro_runner_mut().grant(None, Principal::Trigger(t2), "click_t2", 1, Level::Use, rig.now).expect("use grant");
    let sink0 = rig.transport.sink(0);
    assert!(sink0.send(args_done("e1", "renew", json!({}))));
    assert!(sink0.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()), "first round settled: {:?}", rig.host.bus().snapshot(0).into_iter().filter(|e| matches!(e.kind.as_str(), "round.finished" | "trigger.fired" | "round.started")).map(|e| (e.kind.as_str().to_owned(), e.round, e.data)).collect::<Vec<_>>());
    rig.fire("tg");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert!(names(&rig.requests()[1]).contains(&"macro".to_owned()), "a live use grant makes macro callable: {:?}", names(&rig.requests()[1]));
    assert!(names(&rig.requests()[1]).contains(&"define".to_owned()) == false, "Ring 2 still gets no define");
    rig.host.macro_runner_mut().revoke(None, grant).expect("revoke the use grant");
    let sink1 = rig.transport.sink(1);
    assert!(sink1.send(args_done("e2", "renew", json!({}))));
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    rig.fire("tg");
    assert!(rig.until(|rig| rig.requests().len() == 3));
    assert!(!names(&rig.requests()[2]).contains(&"macro".to_owned()), "revoking the use grant removes macro from the next menu: {:?}", names(&rig.requests()[2]));
}


#[test]
fn w3_f1_revoked_grant_is_not_advertised_when_direct_deliver_starts_the_round() {
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let steps = json!([
        {"id": "c", "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": 5, "y": 5}, "resources": ["hid"], "high_risk": false}},
        {"id": "ret", "after": ["c"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def = rich_macro(
        "f1grant",
        1,
        steps,
        "bool",
        json!(["hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    let mut rig = ManualRig::new(symbols, ProgramRegistry::new());
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    rig.register(0, Ring::Supervisor, ring1);
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(2);
    ring2.lifecycle.renew_mode = RenewMode::Auto;
    let t2 = rig.register(1, Ring::Reactor, ring2);
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink0 = rig.transport.sink(0);
    assert!(sink0.send(rich_trigger_define(def)));
    assert!(sink0.send(done()));
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "publish: {:?}", rig.refused());
    // First call is advertised and works.
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click] | Actions: [M=f1grant v1]");
    let sink1 = rig.transport.sink(1);
    assert!(sink1.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "first call: {:?}", rig.refused());
    assert_eq!(rig.device.acts().len(), 1);
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "f1grant", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 use grant");
    rig.host.macro_runner_mut().revoke(None, grant.id).expect("revoke use");
    // No rig.step()/host.step() here: deliver itself starts the next round.
    rig.fire("r2");
    assert_eq!(rig.requests().len(), 3, "deliver synchronously assembled the new request");
    assert_eq!(
        manual_actions_menu(&rig, 2),
        "Actions: [x=static click]",
        "a revoked grant is not advertised even when deliver is called without an intervening step"
    );
    let sink2 = rig.transport.sink(2);
    assert!(sink2.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    assert_eq!(rig.device.acts().len(), 1, "no further macro effect ran");
}

#[test]
fn w3_f2_program_step_requires_signal_for_publication_and_publisher() {
    let symbols = symbols_config(vec![(
        "static_x",
        "x",
        "static click",
        json!({"click": {"x": 1, "y": 1}}),
    )]);
    let steps = json!([
        {"id": "s0", "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "scan", "args": [1]}},
        {"id": "ret", "after": ["s0"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    let def = rich_macro(
        "needs_signal",
        1,
        steps,
        "bool",
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
        json!({"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false}),
    );
    // Negative: FIRE|RENEW|COMMIT|RUN without SIGNAL cannot publish a program macro.
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rig = ManualRig::new(symbols.clone(), macros_registry(log.clone()));
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    let t1 = rig.register_with_rights(
        0,
        Ring::Supervisor,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN,
        ring1,
    );
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register_with_rights(1, Ring::Reactor, Rights::ALL, ring2);
    rig.register_with_rights(2, Ring::Reactor, Rights::ALL, program_trigger(41, "scan", true));
    assert!(rig.host.kernel().permits(t1, Rights::RUN));
    assert!(!rig.host.kernel().permits(t1, Rights::SIGNAL));
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink0 = rig.transport.sink(0);
    assert!(sink0.send(rich_trigger_define(def.clone())));
    assert!(sink0.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty() && !rig.refused().is_empty()), "publisher refusal reported");
    let reason = rig.refused()[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("publisher lacks") && reason.contains("signal"), "the refusal names the missing execution bit: {reason}");
    assert!(!reason.contains("run"), "RUN is held and is not reported missing: {reason}");
    assert!(rig.events("macro.published").is_empty());
    assert!(rig.events("macro.finished").is_empty());
    assert_eq!(rig.host.macro_runner().registry().len(), 0);
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click]");
    let sink1 = rig.transport.sink(1);
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
    assert!(log.lock().unwrap().is_empty(), "the program never ran for an unprivileged publisher");
    // Positive: adding SIGNAL lets the same RUN publisher publish and execute the program.
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut rig = ManualRig::new(symbols, macros_registry(log.clone()));
    let mut ring1 = model_trigger("r1", Protocol::Functions, vec![]);
    ring1.limits.max_fires = Some(1);
    let t1 = rig.register_with_rights(
        0,
        Ring::Supervisor,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL,
        ring1,
    );
    assert!(rig.host.kernel().permits(t1, Rights::SIGNAL));
    let mut ring2 = symbols_trigger("r2", vec!["static_x"]);
    ring2.limits.max_fires = Some(1);
    rig.register_with_rights(1, Ring::Reactor, Rights::ALL, ring2);
    rig.register_with_rights(2, Ring::Reactor, Rights::ALL, program_trigger(41, "scan", true));
    rig.fire("r1");
    assert!(rig.until(|rig| rig.requests().len() == 1));
    let sink0 = rig.transport.sink(0);
    assert!(sink0.send(rich_trigger_define(def)));
    assert!(sink0.send(done()));
    assert!(rig.until(|rig| !rig.events("macro.published").is_empty() && rig.host.llm_rounds().is_empty()), "legal program publish: {:?}", rig.refused());
    assert_eq!(rig.events("macro.published")[0].data["required_rights"], json!(["signal", "run"]));
    rig.fire("r2");
    assert!(rig.until(|rig| rig.requests().len() == 2));
    assert_eq!(manual_actions_menu(&rig, 1), "Actions: [x=static click] | Actions: [M=needs_signal v1]");
    let sink1 = rig.transport.sink(1);
    assert!(sink1.send(TransportEvent::TextDelta("M".to_owned())));
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "program macro ran: {:?}", rig.refused());
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned", "{}", rig.events("macro.finished")[0].data);
    assert_eq!(log.lock().unwrap().len(), 1, "program ran once: {:?}", log.lock().unwrap());
    assert!(log.lock().unwrap()[0].contains("program:scan"), "{:?}", log.lock().unwrap());
    assert!(sink1.send(done()));
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()));
}

/// W3-r4b: a round deferred on the archive writer keeps a turn snapshot from
/// dispatch. While it waits, the use grant may change; the retry is still a
/// brand-new request and must take the live menu filter, not the snapshot.
/// The first round is assembled with the grant state before the wait; the
/// deferred retry is assembled with the state after the change.
#[cfg(feature = "sqlite")]
#[test]
fn w3_r4b_deferred_sql_round_retry_uses_the_live_macro_grant_menu() {
    use hyperreactor_kernel::host::{
        assembly::{DEFINE_RICH_EXAMPLE, allowed_core_names},
        config::SqlProgramConfig,
    };
    use hyperreactor_kernel::inference::Protocol as RtProtocol;
    let tools_of = |request: &ModelRequest| -> Vec<String> {
        request.tools.as_deref().unwrap_or(&[]).iter().filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
    };
    let base = std::env::temp_dir().join(format!("hyperreact-w3-r4b-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    for title in ["revoke", "grant"] {
        let db = base.join(format!("{title}.sqlite"));
        for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", db.display())); }
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.security.policy = open_policy();
        config.archive.path = Some(db.to_string_lossy().into_owned());
        config.sql_programs.programs.insert("latest".to_owned(), SqlProgramConfig {
            query: "SELECT 1 AS v".to_owned(), bindings: Vec::new(), nodes: None,
        });
        let scripts = (0..12).map(|_| vec![Step::Event(done())]).collect::<Vec<_>>();
        let transport = ScriptedTransport::new(scripts);
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let mut deps = HostDeps::new(device.clone());
        deps.output = Arc::new(RecordingOutput::new());
        deps.clock = Arc::new(ManualClock::new(NOW));
        deps.model = Some(Arc::new(transport.clone()));
        deps.programs = ProgramRegistry::new();
        let mut host = Host::new(config, deps);
        let mut now = NOW;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !host.scene().observed {
            assert!(Instant::now() < deadline, "initial scene observed");
            now += MS;
            host.step(now);
            std::thread::sleep(Duration::from_micros(300));
        }
        let mut cfg = TriggerConfig::default();
        cfg.source.kind = SourceKind::External;
        cfg.source.external = Some(ExternalSpec { channel: "deferred".to_owned() });
        cfg.target.kind = TargetKind::Llm;
        cfg.inference.protocol = Protocol::Functions;
        cfg.input.blocks = vec![
            BlockSpec { kind: BlockKind::Text, text: "look".to_owned(), ..Default::default() },
            BlockSpec { kind: BlockKind::Sql, source: Some("sql:latest".to_owned()), ..Default::default() },
        ];
        cfg.limits.max_fires = Some(100);
        cfg.limits.expires_at_us = Some(1_000_000_000);
        cfg.lifecycle.renew_mode = RenewMode::Auto;
        let handle: Handle = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), now).expect("register");
        let rich: Value = serde_json::from_str(DEFINE_RICH_EXAMPLE).unwrap();
        let def: hyperreactor_kernel::macros::MacroDef = serde_json::from_value(rich["macro"].clone()).unwrap();
        host.macro_runner_mut().publish_approved(def, now).expect("publish the example macro");
        // "revoke": grant exists for round 1 and is withdrawn while round 2 waits.
        // "grant": no grant for round 1; one is issued while round 2 waits.
        let initial_grant = if title == "revoke" {
            Some(host.macro_runner_mut().grant(None, Principal::Trigger(handle), "click_t2", 1, Level::Use, now).expect("initial use grant"))
        } else {
            None
        };
        // Slow the writer enough that round 1's checkpoint is still pending when
        // round 2 is delivered; round 2's request must then be deferred.
        let slow = rusqlite::Connection::open(&db).unwrap();
        slow.execute_batch("CREATE TRIGGER slow_insert BEFORE INSERT ON checkpoints BEGIN SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 12000000) SELECT x FROM c); END;").unwrap();
        host.deliver(Event::ExternalChannel { channel: "deferred".to_owned() }, now);
        let mut first_done = false;
        while Instant::now() < deadline {
            now += MS; host.step(now);
            if transport.requests().len() >= 1 && host.llm_rounds().is_empty() && host.rounds().is_empty() { first_done = true; break; }
            std::thread::sleep(Duration::from_micros(500));
        }
        assert!(first_done, "{title}: first round settled with its request");
        let req1 = transport.requests();
        assert_eq!(req1.len(), 1, "{title}: one request before the deferral");
        assert_eq!(tools_of(&req1[0]).contains(&"macro".to_owned()), title == "revoke", "{title}: round 1 advertises macro iff its grant exists: {:?}", tools_of(&req1[0]));
        assert!(!host.archive().writes_ready(), "{title}: writer still owes round 1's checkpoint");
        // Round 2 snapshots the round-1 recipe at deliver, then waits for the writer.
        host.deliver(Event::ExternalChannel { channel: "deferred".to_owned() }, now);
        for _ in 0..10 { now += MS; host.step(now); std::thread::sleep(Duration::from_millis(1)); }
        assert_eq!(transport.requests().len(), 1, "{title}: second request is deferred, nothing sent on a stale recipe");
        let before = allowed_core_names(&host, handle, Ring::Reactor, RtProtocol::Functions);
        if title == "revoke" {
            assert!(before.contains("macro"), "slot recipe still offers macro before the revoke");
            host.macro_runner_mut().revoke(None, initial_grant.expect("grant id")).expect("revoke use grant while the round waits");
        } else {
            assert!(!before.contains("macro"), "slot recipe has no macro before the new grant");
            host.macro_runner_mut().grant(None, Principal::Trigger(handle), "click_t2", 1, Level::Use, now).expect("grant use while the round waits");
        }
        let allowed_now = allowed_core_names(&host, handle, Ring::Reactor, RtProtocol::Functions);
        assert_eq!(allowed_now.contains("macro"), title == "grant", "{title}: slot recipe is live after the change: {allowed_now:?}");
        let mut sent = false;
        let retry_deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < retry_deadline {
            host.step(now);
            if transport.requests().len() >= 2 { sent = true; break; }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(sent, "{title}: deferred round retried and its request was sent");
        let reqs = transport.requests();
        let tools2 = tools_of(&reqs[1]);
        assert_eq!(
            tools2.contains(&"macro".to_owned()),
            title == "grant",
            "{title}: the retried request follows the live grant, not the defer-time snapshot: {tools2:?}"
        );
        assert!(!tools2.contains(&"define".to_owned()), "{title}: Ring 2 never gets define: {tools2:?}");
        drop(slow);
        drop(host);
        for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", db.display())); }
    }
    let _ = std::fs::remove_dir(&base);
}

#[test]
fn symbol_config_validation_pins_name_code_label_and_action_bounds() {
    use hyperreactor_kernel::host::config::ConfigError;

    let check_symbols = |symbols: serde_json::Value| {
        HostConfig::check(
            &json!({"device": {"url": "about:blank"}, "symbols": symbols}).to_string(),
            0,
        )
    };
    let errors_for = |symbols: serde_json::Value| {
        let text = symbols.to_string();
        match check_symbols(symbols) {
            Ok(_) => panic!("symbols configuration must be refused: {text}"),
            Err(errors) => errors,
        }
    };
    let click = json!({"click": {"x": 15, "y": 25}});

    // An omitted symbols section is an empty catalog.
    let (defaults, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .expect("an omitted symbols section uses the documented default");
    assert!(defaults.symbols.is_empty());

    // Inclusive bounds: a 128-byte name, a digit code, a 64-byte UTF-8 label
    // and an optional omitted label are all accepted.
    let (valid, _) = check_symbols(json!([
        {"name": "tap", "code": "t", "action": click.clone()},
        {"name": "a".repeat(128), "code": "0", "label": "é".repeat(32), "action": {"click": {"x": 1, "y": 2}}}
    ]))
    .expect("documented symbol fields are accepted at inclusive bounds");
    assert_eq!(valid.symbols.len(), 2);
    assert_eq!(valid.symbols[0].name, "tap");
    assert_eq!(valid.symbols[0].code, "t");
    assert_eq!(valid.symbols[0].label, "");
    assert_eq!(valid.symbols[0].action, click);
    assert_eq!(valid.symbols[1].name.len(), 128);
    assert_eq!(valid.symbols[1].label.len(), 64);

    // A symbol name must be 1–128 bytes without whitespace.
    let name_rule = "a symbol name must be 1–128 bytes without whitespace";
    for name in [
        String::new(),
        " ".to_owned(),
        "a b".to_owned(),
        "tab\tname".to_owned(),
        "a".repeat(129),
    ] {
        let errors = errors_for(json!([{
            "name": name,
            "code": "x",
            "action": click.clone()
        }]));
        assert_eq!(
            errors,
            [ConfigError::new("symbols[0].name", name_rule)],
            "name={name:?}"
        );
    }
    let errors = errors_for(json!([
        {"name": "tap", "code": "a", "action": click.clone()},
        {"name": "tap", "code": "b", "action": click.clone()}
    ]));
    assert_eq!(
        errors,
        [ConfigError::new(
            "symbols[1].name",
            "symbol name `tap` is declared more than once"
        )]
    );

    // A symbol code is exactly one ASCII letter or digit.
    let code_rule = "a symbol code must be one ASCII letter or digit";
    for code in ["", "AB", "é", "_", "!", "a1"] {
        let errors = errors_for(json!([{
            "name": "tap",
            "code": code,
            "action": click.clone()
        }]));
        assert_eq!(
            errors,
            [ConfigError::new("symbols[0].code", code_rule)],
            "code={code:?}"
        );
    }
    for code in ["a", "Z", "0", "9"] {
        check_symbols(json!([{
            "name": "tap",
            "code": code,
            "action": click.clone()
        }]))
        .unwrap_or_else(|errors| panic!("code={code:?} should be accepted: {errors:?}"));
    }

    // A label is at most 64 bytes without control characters.
    let label_rule = "a symbol label is at most 64 bytes without control characters";
    for label in ["a".repeat(65), "é".repeat(33), "ok\u{1}bad".to_owned()] {
        let errors = errors_for(json!([{
            "name": "tap",
            "code": "x",
            "label": label,
            "action": click.clone()
        }]));
        assert_eq!(
            errors,
            [ConfigError::new("symbols[0].label", label_rule)],
            "label={label:?}"
        );
    }

    // The action must deserialize as a kernel action with a host effect.
    let action_rule =
        "the action must be a kernel action object such as {\"click\":{\"x\":1,\"y\":2}}";
    for symbol in [
        json!({"name": "tap", "code": "x"}),
        json!({"name": "tap", "code": "x", "action": {}}),
        json!({"name": "tap", "code": "x", "action": {"not_an_action": {}}}),
        json!({"name": "tap", "code": "x", "action": "click"}),
    ] {
        let errors = errors_for(json!([symbol]));
        assert_eq!(
            errors,
            [ConfigError::new("symbols[0].action", action_rule)],
            "symbol={symbol}"
        );
    }
    let errors = errors_for(json!([{
        "name": "release",
        "code": "d",
        "label": "release button",
        "action": {"button_up": {"button": "left"}}
    }]));
    assert_eq!(
        errors,
        [ConfigError::new(
            "symbols[0].action",
            "the action has no host effect mapping (check the target and action kind)"
        )]
    );
}
