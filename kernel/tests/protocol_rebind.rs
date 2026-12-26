//! Protocol edits must stay bound to the immutable prefix and recipe.
//!
//! `inference.protocol` is immutable: an in-place `set` is refused before any
//! mutation, so the next real model request keeps the old instructions, tool
//! menu and parser. A different protocol is reachable only through a
//! compatible replacement prefix (`copy`/`new` here; a brand new prefix is
//! registered by the host).
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::ActOp,
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol as ConfigProtocol, RenewMode,
            SourceKind, TargetKind,
        },
        field::{lookup, ChangeClass, FieldPath},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        llm,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind, ObsEvent},
    security::{Mode, Policy, Rule},
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::{Event, ReplaceError},
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 1_000_000;

fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

struct Fixture {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: ScriptedTransport,
    now: u64,
}

impl Fixture {
    fn new(scripts: Vec<Vec<Step>>) -> Self {
        let mut config = HostConfig::default();
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = ScriptedTransport::new(scripts);
        let host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output,
                model: Some(Arc::new(transport.clone())),
                bus: EventBus::default(),
                programs: Default::default(),
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        let mut fixture = Self { host, device, transport, now: NOW };
        assert!(
            fixture.until(|f| f.host.scene().observed),
            "the host observed the scene"
        );
        fixture
    }

    fn step(&mut self) {
        self.host.step(self.now);
        self.now += 1_000;
    }

    fn until(&mut self, done: impl Fn(&Self) -> bool) -> bool {
        for _ in 0..4_000 {
            self.step();
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        false
    }

    fn settle(&mut self) {
        assert!(
            self.until(|f| f.host.rounds().is_empty() && f.host.llm_rounds().is_empty()),
            "the round did not end"
        );
    }

    fn register(&mut self, slot: usize, ring: Ring, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, ring, Rights::ALL, Arc::new(config), self.now)
            .expect("the instance is registered")
    }

    fn deliver(&mut self, channel: &str) -> usize {
        let started = self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
        self.now += 1_000;
        started
    }

    fn events(&self, kind: &EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| &event.kind == kind)
            .collect()
    }

    fn refused(&self) -> Vec<ObsEvent> {
        self.events(&EventKind::Other("intent.refused".to_owned()))
    }

    fn refused_tg(&self) -> Vec<ObsEvent> {
        self.refused()
            .into_iter()
            .filter(|event| event.data["op"] == "tg")
            .collect()
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }
}

fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

fn completed() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn text(delta: &str) -> Step {
    Step::Event(TransportEvent::TextDelta(delta.to_owned()))
}

/// An external model instance with one text block. The functions protocol
/// carries core tools and the tail offers; the compact protocol carries no
/// core catalog, only the C/S tail menu and instructions.
fn model(protocol: ConfigProtocol, channel: &str, prompt: &str, max_fires: u32) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = protocol;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: prompt.to_owned(),
        ..Default::default()
    }];
    config.input.tools.core = protocol == ConfigProtocol::Functions;
    config.input.tools.tail = vec!["click".to_owned(), "speak".to_owned()];
    config.limits.max_fires = Some(max_fires);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn tool_names(request: &ModelRequest) -> Vec<String> {
    request
        .tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn stable_menu(request: &ModelRequest) -> String {
    menu(request)
        .lines()
        .filter(|line| !line.starts_with("[HR_CLOCK]"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn menu(request: &ModelRequest) -> String {
    let last = request.input.last().expect("a round suffix");
    last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn refusal_reason(event: &ObsEvent) -> String {
    event.data["reason"].as_str().unwrap_or_default().to_owned()
}

fn assert_functions_request(request: &ModelRequest, prompt: &str) {
    assert!(
        request.instructions.is_none(),
        "a Functions request carries no Compact/Symbols instructions: {:?}",
        request.instructions
    );
    let tools = tool_names(request);
    assert!(tools.iter().any(|name| name == "click"), "Functions keeps its tool catalog: {tools:?}");
    assert!(tools.iter().any(|name| name == "tg"), "a Ring 0 operator keeps tg: {tools:?}");
    let menu = menu(request);
    assert!(menu.contains(prompt), "the Functions suffix text is present: {menu}");
    assert!(menu.contains("Actions: [click, speak]"), "the Functions menu is unchanged: {menu}");
    assert!(!menu.contains("Actions: [C"), "the Compact C/S menu must not appear: {menu}");
}

fn assert_compact_request(request: &ModelRequest, prompt: &str) {
    let instructions = request.instructions.as_deref().expect("Compact carries instructions");
    assert!(
        instructions.contains("Raw grammar: C x y; S text; A id;"),
        "the Compact instructions reach the real request: {instructions}"
    );
    assert!(
        instructions.contains("Commands only"),
        "the request uses the Compact protocol profile: {instructions}"
    );
    let tools = tool_names(request);
    assert!(tools.is_empty(), "Compact carries no function catalog: {tools:?}");
    let menu = menu(request);
    assert!(menu.contains(prompt), "the Compact suffix text is present: {menu}");
    assert!(menu.contains("Actions: [C, S]"), "the Compact menu uses C and S: {menu}");
    assert!(!menu.contains("Actions: [click"), "the Functions click menu must not remain: {menu}");
}

/// A click with the given coordinates reached the recording device.
fn clicked(fixture: &Fixture, x: f64, y: f64) -> bool {
    fixture
        .acts()
        .iter()
        .any(|act| act.op == ActOp::Click && act.at.map(|p| (p.x, p.y)) == Some((x, y)))
}

#[test]
fn bound_functions_and_compact_protocol_sets_are_refused_without_partial_state() {
    let scripts = vec![
        // T3 (Functions) baseline round.
        vec![call("f0", "click", r#"{"x":1,"y":2}"#), completed()],
        // T1 operator: no grant on T3.
        vec![call("o0", "tg", &json!({"cmd": r#"set T3 {"inference":{"protocol":"compact"}}"#}).to_string()), completed()],
        // T1 operator: only read:inference.protocol on T3.
        vec![call("o1", "tg", &json!({"cmd": r#"set T3 {"inference":{"protocol":"compact"}}"#}).to_string()), completed()],
        // T1 operator: write:inference.protocol on T3, still refused (immutable).
        vec![call("o2", "tg", &json!({"cmd": r#"set T3 {"inference":{"protocol":"compact"}}"#}).to_string()), completed()],
        // T3 next real round after the refused set: the old Functions recipe.
        vec![call("f1", "click", r#"{"x":3,"y":4}"#), completed()],
        // T2 (Compact) baseline round.
        vec![text("C 5 6;"), completed()],
        // T1 operator: write:inference.protocol on T2, reverse edit refused.
        vec![call("o3", "tg", &json!({"cmd": r#"set T2 {"inference":{"protocol":"functions"}}"#}).to_string()), completed()],
        // T2 next real round after the refused set: the old Compact recipe.
        vec![text("C 7 8;"), completed()],
    ];
    let mut f = Fixture::new(scripts);
    let op = f.register(0, Ring::System, model(ConfigProtocol::Functions, "op", "operator prompt", 20));
    let compact_target = f.register(1, Ring::Reactor, model(ConfigProtocol::Compact, "compact-target", "compact target prompt", 5));
    let functions_target = f.register(2, Ring::Reactor, model(ConfigProtocol::Functions, "functions-target", "functions target prompt", 5));

    // Baseline request for T3, before any edit attempt.
    assert_eq!(f.deliver("functions-target"), 1);
    f.settle();
    let before_request = f.transport.requests().last().expect("baseline request").clone();
    assert_functions_request(&before_request, "functions target prompt");
    assert!(clicked(&f, 1.0, 2.0), "the baseline scripted Functions click reached the device");
    assert!(!clicked(&f, 3.0, 4.0), "the baseline did not emit the later click yet");

    let before_config = f.host.kernel().config(functions_target).expect("T3 config").clone();
    let before_version = f.host.kernel().config_version(functions_target).expect("T3 version");
    let before_state = f.host.kernel().state(functions_target).expect("T3 state");

    // Without any grant the ordinary permission gate still refuses first.
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    assert_eq!(f.refused_tg().len(), 1, "the ungranted set is refused: {:?}", f.refused());
    assert!(refusal_reason(&f.refused_tg()[0]).contains("Denied"));
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().state(functions_target).unwrap(), before_state);

    // A read-only grant is not a write grant.
    f.host.harness_mut().allow(op, functions_target, "read:inference.protocol").unwrap();
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    assert_eq!(f.refused_tg().len(), 2, "a read-only holder is still refused");
    assert!(refusal_reason(&f.refused_tg()[1]).contains("Denied"));
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().state(functions_target).unwrap(), before_state);

    // Authorised write: the immutable change class refuses the whole edit.
    f.host.harness_mut().allow(op, functions_target, "write:inference.protocol").unwrap();
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    assert_eq!(f.refused_tg().len(), 3, "the authorised protocol edit is refused: {:?}", f.refused());
    let reason = refusal_reason(&f.refused_tg()[2]);
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config(functions_target).unwrap().inference.protocol, ConfigProtocol::Functions);
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().state(functions_target).unwrap(), before_state);

    // The kernel's own typed refusal for a direct replacement attempt.
    let mut next = (**f.host.kernel().config(functions_target).unwrap()).clone();
    next.inference.protocol = ConfigProtocol::Compact;
    let typed = f.host.kernel_mut().replace_config(
        functions_target,
        Arc::new(next),
        ConfigVersion::new(before_version + 1).unwrap(),
        f.now,
    );
    assert_eq!(
        typed,
        Err(ReplaceError::NotEditable {
            path: "inference.protocol".into(),
            class: ChangeClass::Immutable,
        }),
        "the typed kernel error names the path and class"
    );
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().state(functions_target).unwrap(), before_state);
    let events_after_refusals = f.host.harness_mut().drain_events();
    assert!(
        !events_after_refusals.iter().any(|event| matches!(event, hyperreactor_kernel::harness::HarnessEvent::Config(c) if c.kind == hyperreactor_kernel::contract::ConfigEventKind::Edited)),
        "a refused edit emits no edited event: {events_after_refusals:?}"
    );

    // The next real T3 request is built from the same Functions recipe.
    assert_eq!(f.deliver("functions-target"), 1);
    f.settle();
    let after_request = f.transport.requests().last().expect("next T3 request").clone();
    assert_functions_request(&after_request, "functions target prompt");
    assert_eq!(after_request.instructions, before_request.instructions);
    assert_eq!(after_request.tools, before_request.tools);
    assert_eq!(stable_menu(&after_request), stable_menu(&before_request), "the menu suffix is unchanged");
    assert!(clicked(&f, 3.0, 4.0), "the scripted Functions click is accepted after the refusal");
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));

    // Reverse direction: an idle Compact instance refusing Functions.
    assert_eq!(f.deliver("compact-target"), 1);
    f.settle();
    let compact_before = f.transport.requests().last().expect("Compact baseline").clone();
    assert_compact_request(&compact_before, "compact target prompt");
    assert!(clicked(&f, 5.0, 6.0), "the scripted Compact C 5 6; reached the device");
    let compact_config = f.host.kernel().config(compact_target).unwrap().clone();
    let compact_version = f.host.kernel().config_version(compact_target).unwrap();
    let compact_state = f.host.kernel().state(compact_target).unwrap();
    f.host.harness_mut().allow(op, compact_target, "write:inference.protocol").unwrap();
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    assert_eq!(f.refused_tg().len(), 4, "Compact -> Functions is refused too: {:?}", f.refused());
    let reason = refusal_reason(&f.refused_tg()[3]);
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(f.host.kernel().config(compact_target).unwrap().to_value(), compact_config.to_value());
    assert_eq!(f.host.kernel().config(compact_target).unwrap().inference.protocol, ConfigProtocol::Compact);
    assert_eq!(f.host.kernel().config_version(compact_target), Some(compact_version));
    assert_eq!(f.host.kernel().state(compact_target).unwrap(), compact_state);
    assert_eq!(f.deliver("compact-target"), 1);
    f.settle();
    let compact_after = f.transport.requests().last().expect("next Compact request").clone();
    assert_compact_request(&compact_after, "compact target prompt");
    assert_eq!(compact_after.instructions, compact_before.instructions);
    assert_eq!(compact_after.tools, compact_before.tools);
    assert_eq!(stable_menu(&compact_after), stable_menu(&compact_before));
    assert!(clicked(&f, 7.0, 8.0), "the scripted Compact C 7 8; is accepted after the refusal");
    assert_eq!(f.host.kernel().config(compact_target).unwrap().to_value(), compact_config.to_value());

    // The contract registry says the protocol cannot be edited in place.
    let spec = lookup(&FieldPath::parse("inference.protocol").expect("canonical path"))
        .expect("inference.protocol is registered");
    assert_eq!(spec.change, ChangeClass::Immutable);
    assert!(!spec.change.editable_in_delta());
    assert!(!spec.verbs.write, "only readable on an existing instance");
}

#[test]
fn copying_a_functions_instance_to_compact_without_a_compatible_prefix_is_refused() {
    let line = r#"copy T3 {"inference":{"protocol":"compact"},"source":{"kind":"external","external":{"channel":"copied-compact"}}}"#;
    let scripts = vec![vec![call("c1", "tg", &json!({"cmd": line}).to_string()), completed()]];
    let mut f = Fixture::new(scripts);
    let op = f.register(0, Ring::System, model(ConfigProtocol::Functions, "op", "operator prompt", 5));
    let _compact = f.register(1, Ring::Reactor, model(ConfigProtocol::Compact, "compact-target", "compact target prompt", 5));
    let functions = f.register(2, Ring::Reactor, model(ConfigProtocol::Functions, "functions-target", "functions target prompt", 5));
    // The production root-grant path: `read` on the source also mirrors an
    // archive Read on the source's branch, which a copy's lineage check needs.
    for right in ["read", "new", "copy"] {
        f.host.allow_root(op, functions, right).unwrap();
    }
    let before = f.host.kernel().config(functions).unwrap().clone();
    let version = f.host.kernel().config_version(functions).unwrap();
    let state = f.host.kernel().state(functions).unwrap();
    let before_live = f.host.kernel().live_instances();
    let t4_before = f.host.harness().resolve("T4").is_ok();
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    assert_eq!(f.refused_tg().len(), 1, "copy cannot bind the old Functions prefix to Compact: {:?}", f.refused());
    let reason = refusal_reason(&f.refused_tg()[0]);
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(f.host.kernel().config(functions).unwrap().to_value(), before.to_value());
    assert_eq!(f.host.kernel().config_version(functions), Some(version));
    assert_eq!(f.host.kernel().state(functions).unwrap(), state);
    assert_eq!(f.host.kernel().live_instances(), before_live, "the refused copy creates no child slot");
    assert_eq!(f.host.harness().resolve("T4").is_ok(), t4_before, "the refused copy creates no T4 instance");
}

#[test]
fn an_existing_functions_trigger_copies_a_compatible_compact_prefix_and_the_next_request_is_compact() {
    let line = r#"copy T2 {"source":{"kind":"external","external":{"channel":"copied-compact"}},"limits":{"max_fires":1,"expires_at_us":1000000000}}"#;
    let scripts = vec![
        vec![call("c1", "tg", &json!({"cmd": line}).to_string()), completed()],
        vec![text("C 10 20;"), completed()],
    ];
    let mut f = Fixture::new(scripts);
    // The operator is an existing Functions instance with the full grammar.
    let op = f.register(0, Ring::System, model(ConfigProtocol::Functions, "op", "operator prompt", 5));
    let compact_seed = f.register(1, Ring::Reactor, model(ConfigProtocol::Compact, "compact-seed", "compact seed prompt", 5));
    let _functions = f.register(2, Ring::Reactor, model(ConfigProtocol::Functions, "functions-target", "functions target prompt", 5));
    for right in ["read", "new", "copy"] {
        f.host.allow_root(op, compact_seed, right).unwrap();
    }
    assert_eq!(f.deliver("op"), 1);
    f.settle();
    let op_request = f.transport.requests().last().expect("operator request").clone();
    assert_functions_request(&op_request, "operator prompt");
    let refused = f.refused_tg();
    assert!(refused.is_empty(), "the authorized copy of the compatible Compact seed succeeds: {refused:?}");
    let copied = f.host.harness().resolve("T4").expect("copy creates the next free slot T4");
    assert_ne!(copied, compact_seed);
    assert_eq!(f.host.kernel().ring(copied), Some(Ring::Reactor));
    let copied_config = f.host.kernel().config(copied).unwrap().clone();
    assert_eq!(copied_config.inference.protocol, ConfigProtocol::Compact);
    assert_eq!(copied_config.source.external.as_ref().expect("external source").channel, "copied-compact");
    assert!(!f.host.kernel().macro_only(copied));

    // The copied instance's next real ModelRequest is Compact end to end.
    assert_eq!(f.deliver("copied-compact"), 1);
    f.settle();
    let requests = f.transport.requests();
    assert_eq!(requests.len(), 2, "the operator's copy round and the copied Compact round");
    let compact_request = &requests[1];
    let instructions = compact_request.instructions.as_deref().expect("the copied Compact request carries instructions");
    assert!(instructions.contains("Raw grammar: C x y; S text; A id;"), "the copied request uses Compact instructions: {instructions}");
    assert!(instructions.contains("Commands only"), "the copied request uses the Compact profile: {instructions}");
    assert!(tool_names(compact_request).is_empty(), "the copied Compact request carries no function catalog");
    let copied_menu = menu(compact_request);
    assert!(copied_menu.contains("compact seed prompt"), "the copied suffix text is present: {copied_menu}");
    // A copy inherits the configuration but not capability grants (HID/TTS),
    // so the Compact menu is the Compact format with no executable action.
    assert!(copied_menu.contains("Actions: []"), "no HID/TTS grant is inherited, so C/S stay unoffered: {copied_menu}");
    assert!(!copied_menu.contains("Actions: [click"), "the Functions click menu must not remain: {copied_menu}");
    assert!(!clicked(&f, 10.0, 20.0), "without HID the scripted C 10 20; reaches no device action");
    assert!(f.events(&EventKind::RoundCommitted).len() >= 1, "the operator's copy round commits");
    assert!(f.host.kernel().config(copied).is_none(), "the copied instance had max_fires=1 and ended after its one Compact round");
}

#[test]
fn an_inflight_functions_round_keeps_its_old_recipe_after_a_refused_protocol_set() {
    let scripts = vec![
        // T3's old round stays open (Block waits for cancellation).
        vec![Step::Block],
        // T1 operator issues the protocol edit while T3 is in flight.
        vec![call("o1", "tg", &json!({"cmd": r#"set T3 {"inference":{"protocol":"compact"}}"#}).to_string()), completed()],
        // T3's next real round after the old round drains.
        vec![call("f2", "click", r#"{"x":30,"y":40}"#), completed()],
    ];
    let mut f = Fixture::new(scripts);
    let op = f.register(0, Ring::System, model(ConfigProtocol::Functions, "op", "operator prompt", 20));
    let _compact = f.register(1, Ring::Reactor, model(ConfigProtocol::Compact, "compact-target", "compact target prompt", 5));
    let functions_target = f.register(2, Ring::Reactor, model(ConfigProtocol::Functions, "functions-target", "functions target prompt", 5));
    f.host.harness_mut().allow(op, functions_target, "write:inference.protocol").unwrap();

    assert_eq!(f.deliver("functions-target"), 1);
    assert!(
        f.until(|f| f.transport.requests().len() == 1 && f.host.llm_rounds().len() == 1),
        "the old Functions round is in flight"
    );
    let before_config = f.host.kernel().config(functions_target).unwrap().clone();
    let before_version = f.host.kernel().config_version(functions_target).unwrap();
    let before_state = f.host.kernel().state(functions_target).unwrap();
    assert_eq!(before_state.inflight(), 1);
    let first_request = f.transport.requests()[0].clone();
    assert_functions_request(&first_request, "functions target prompt");
    assert!(f.events(&EventKind::RoundFinished).is_empty(), "the old round has not finished");

    // The authorized edit is refused while the old round is still in flight.
    assert_eq!(f.deliver("op"), 1);
    assert!(
        f.until(|f| f.events(&EventKind::RoundFinished).iter().any(|event| event.trigger == Some(op))),
        "the operator round finished"
    );
    assert_eq!(f.refused_tg().len(), 1, "the in-flight protocol set is refused: {:?}", f.refused());
    let reason = refusal_reason(&f.refused_tg()[0]);
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().state(functions_target).unwrap(), before_state, "the in-flight state is untouched");
    assert_eq!(f.transport.requests().len(), 2, "no new target round was started while the old one is in flight");
    assert_eq!(f.host.llm_rounds().len(), 1, "the old target round is still the one in flight");

    // The old round closes on its old recipe; no parked protocol edit appears.
    let id = f.host.llm_rounds()[0].id;
    llm::cancel_round(&mut f.host, id, "the test is done with the old round", f.now);
    f.settle();
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
    assert_eq!(f.host.kernel().config_version(functions_target), Some(before_version));
    assert_eq!(f.host.kernel().config(functions_target).unwrap().inference.protocol, ConfigProtocol::Functions);

    // After the drain the next real round is still the old protocol/recipe.
    assert_eq!(f.deliver("functions-target"), 1);
    f.settle();
    let requests = f.transport.requests();
    assert_eq!(requests.len(), 3, "old target request, operator command, next target request");
    let next_request = &requests[2];
    assert_functions_request(next_request, "functions target prompt");
    assert_eq!(next_request.instructions, first_request.instructions);
    assert_eq!(next_request.tools, first_request.tools);
    assert_eq!(stable_menu(next_request), stable_menu(&first_request), "old and next menus both stay Functions");
    assert!(clicked(&f, 30.0, 40.0), "the next Functions click is accepted");
    assert_eq!(f.host.kernel().config(functions_target).unwrap().to_value(), before_config.to_value());
}
