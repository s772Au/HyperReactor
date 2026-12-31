//! P01/P02: model-visible clock, relative `tg sleep`, Grace reminder and
//! aging self-check notices. Every case drives the real Host with a scripted
//! model transport and asserts the actual outgoing ModelRequest.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind,
            TargetKind,
        },
        state::{StateParts, Status, TriggerState},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::EventKind,
    prompt::Offer,
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    tools::Action,
    triggers::Event,
};
use serde_json::{Value, json};
use std::{sync::Arc, thread, time::Duration};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const FAR: u64 = 9_000_000_000_000_000;

fn completed() -> Step { Step::Event(TransportEvent::Completed { usage: None }) }
fn text(delta: &str) -> Step { Step::Event(TransportEvent::TextDelta(delta.to_owned())) }
fn tg_sleep(call_id: &str, delay: u64) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: "tg".to_owned(),
        arguments: json!({"cmd": format!("sleep {delay}")}).to_string(),
    })
}
fn tg_line(call_id: &str, cmd: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: "tg".to_owned(),
        arguments: json!({"cmd": cmd}).to_string(),
    })
}

fn model(protocol: Protocol) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "*" .to_owned() });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = protocol;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the screen".to_owned(),
        ..Default::default()
    }];
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(FAR);
    config.lifecycle.renew_mode = RenewMode::Explicit;
    config
}

struct Rig {
    host: Host,
    transport: ScriptedTransport,
    now: u64,
}

impl Rig {
    fn new(scripts: Vec<Vec<Step>>, now: u64) -> Self {
        Self::new_with_config(scripts, now, HostConfig::default())
    }
    fn new_with_config(scripts: Vec<Vec<Step>>, now: u64, mut config: HostConfig) -> Self {
        config.security.policy = open_policy();
        let transport = ScriptedTransport::new(scripts);
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.model = Some(Arc::new(transport.clone()));
        deps.output = Arc::new(RecordingOutput::new());
        deps.clock = Arc::new(ManualClock::new(now));
        let host = Host::new(config, deps);
        Self { host, transport, now }
    }
    fn register(&mut self, slot: usize, v_ring: Ring, config: TriggerConfig) -> Handle {
        self.host.register(slot, v_ring, Rights::ALL, Arc::new(config), self.now).unwrap()
    }
    fn settle_at(&mut self, now: u64) {
        for _ in 0..4000 {
            self.host.step(now);
            if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                return;
            }
            thread::sleep(Duration::from_micros(200));
        }
        panic!("host did not become idle at {now}");
    }
    fn events(&self, kind: &EventKind) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host.bus().snapshot(0).into_iter().filter(|e| &e.kind == kind).collect()
    }
}

/// Formal JSON document entry: parse, shape-resolve, construct the Host and
/// register every planned Trigger through Host::register_planned.
fn boot_doc(doc: Value, transport: ScriptedTransport, now: u64) -> (Host, Vec<Handle>) {
    let mut config = HostConfig::from_json_str(&doc.to_string()).expect("document parses");
    config.security.policy = open_policy();
    let planned = config.resolve(now).expect("document resolves").triggers;
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(transport));
    deps.output = Arc::new(RecordingOutput::new());
    deps.clock = Arc::new(ManualClock::new(now));
    let mut host = Host::new(config, deps);
    let mut handles = Vec::new();
    for trigger in &planned {
        handles.push(host.register_planned(trigger, now).unwrap_or_else(|e| panic!("trigger {}: {e:?}", trigger.id)));
    }
    // `hr-host` applies the resolved root grants after all planned Triggers
    // exist; reproduce that formal step in tests that declare root_grants.
    for trigger in &planned {
        for grant in &trigger.grants {
            let holder = planned.iter().position(|p| p.id == grant.holder).map(|i| handles[i]).expect("holder is planned");
            let target = planned.iter().position(|p| p.id == grant.target).map(|i| handles[i]).expect("target is planned");
            host.allow_root(holder, target, &grant.op).unwrap_or_else(|error| panic!("root grant {}: {error}", grant.op));
        }
    }
    host.step(now);
    (host, handles)
}

fn doc_with_triggers(triggers: Vec<Value>) -> Value {
    json!({
        "device": {"url": "page.html"},
        "panel": {"port": 0},
        "tools": {"enabled": false},
        "kernel": {"slots": 8, "admission": {"base_rpm": 100, "hard_rpm": 200, "voice_rpm": 0, "concurrency": 8, "voice_slots": 0}},
        "model": {"kind": "script", "path": "unused.json", "provider": "scripted", "model": "scripted"},
        "symbols": [{"name": "tap", "code": "t", "label": "tap here", "action": {"click": {"x": 15, "y": 25}}}],
        "triggers": triggers
    })
}

fn external_json(channel: &str, protocol: &str) -> Value {
    let mut trigger = json!({
        "rights": ["fire","hid","tts","hud","virtual","commit","revoke","renew","condition","message","frequency","capture","view","inference","signal","run","delegate_frame"],
        "source": {"kind": "external", "external": {"channel": channel}},
        "target": {"kind": "llm"},
        "inference": {"protocol": protocol, "effort": "none"},
        "input": {"blocks": [{"kind": "text", "text": format!("look at the screen {channel}")}], "tools": {"core": true, "tail": []}},
        "limits": {"max_fires": 1, "expires_at_us": FAR, "budget": {"rpm_class": "shared"}},
        "output": {"actions": ["click"]},
        "lifecycle": {"renew_mode": "explicit"}
    });
    if protocol == "symbols" {
        trigger["input"]["tools"]["tail"] = json!(["tap"]);
    }
    trigger
}

fn request_text(request: &ModelRequest) -> String {
    let mut out = Vec::new();
    for item in &request.input {
        if let Some(content) = item["content"].as_array() {
            for part in content {
                if let Some(t) = part["text"].as_str() { out.push(t.to_owned()); }
            }
        }
    }
    out.join("\n")
}
fn request_wire(request: &ModelRequest) -> String {
    json!({
        "model": request.model,
        "provider": request.provider,
        "input": request.input,
        "tools": request.tools,
        "instructions": request.instructions,
        "effort": request.effort,
        "max_output": request.max_output,
        "stream": request.stream
    }).to_string()
}

#[test]
fn clock_notice_is_in_actual_functions_compact_and_symbols_requests() {
    let now = 1_234_567u64;
    for (protocol, name) in [(Protocol::Functions, "functions"), (Protocol::Compact, "compact"), (Protocol::Symbols, "symbols")] {
        let transport = ScriptedTransport::new(vec![vec![completed()]]);
        let channel = format!("clock-{name}");
        let doc = doc_with_triggers(vec![external_json(&channel, name)]);
        let (mut host, handles) = boot_doc(doc, transport.clone(), now);
        assert_eq!(host.deliver(Event::ExternalChannel { channel: channel.clone() }, now), 1, "{name} fires once");
        for _ in 0..4000 {
            host.step(now);
            if host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
            thread::sleep(Duration::from_micros(200));
        }
        let requests = transport.requests();
        assert_eq!(requests.len(), 1, "{name}: exactly one real request");
        let wire = request_wire(&requests[0]);
        assert!(wire.contains("[HR_CLOCK] now_ms=1234"), "{name}: actual request has floored clock: {wire}");
        if protocol != Protocol::Symbols {
            assert!(request_text(&requests[0]).contains("[HR_CLOCK] now_ms=1234"), "{name}: visible in trailing input text");
        }
        assert_eq!(host.kernel().state(handles[0]).unwrap().status(), Status::Exhausted);
    }
}

#[test]
fn clock_updates_between_rounds_and_never_enters_committed_history() {
    let mut rig = Rig::new(vec![vec![text("FIRST_OUTPUT"), tg_line("renew1", "+"), completed()], vec![text("SECOND_OUTPUT"), completed()]], 1_234_567);
    let mut config = model(Protocol::Functions);
    config.limits.max_fires = Some(2);
    let handle = rig.register(0, Ring::System, config);
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, rig.now), 1);
    rig.settle_at(rig.now);
    let now2 = 2_999_999u64;
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, now2), 1);
    rig.settle_at(now2);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(request_wire(&requests[0]).contains("[HR_CLOCK] now_ms=1234"));
    assert!(request_wire(&requests[1]).contains("[HR_CLOCK] now_ms=2999"));

    // Committed branch bytes are identical to what the model produced: the
    // notice was never in round.suffix/CachePoint. The second request reads
    // FIRST_OUTPUT from committed history, and that history carries no clock.
    let second_history = request_text(&requests[1]);
    assert!(second_history.contains("FIRST_OUTPUT"));
    assert_eq!(second_history.matches("[HR_CLOCK]").count(), 1, "one clock line for this request only");
    assert!(second_history.contains("[HR_CLOCK] now_ms=2999"));
    assert!(!second_history.contains("now_ms=1234"), "the previous request's volatile clock was never committed");
    let host = &mut rig.host;
    #[cfg(feature = "sqlite")]
    {
        // Check the stored second commit in addition to the live request.
        for _ in 0..200 {
            host.step(now2);
            if host.archive().head(Some(handle)).is_some() { break; }
            thread::sleep(Duration::from_millis(5));
        }
        let head = host.archive().head(Some(handle)).expect("second commit archived");
        let point = host.archive().prefix(head).expect("prefix exists");
        let items: Vec<Value> = point.items().cloned().collect();
        let bytes = serde_json::to_string(&items).expect("history serializes");
        assert!(bytes.contains("SECOND_OUTPUT"), "the second commit must be visible");
        assert!(!bytes.contains("[HR_CLOCK]"), "CachePoint delta has no clock: {bytes}");
    }
    assert_eq!(host.kernel().state(handle).unwrap().status(), Status::Exhausted);
}

fn settle_host(host: &mut Host, now: u64) {
    for _ in 0..4000 {
        host.step(now);
        if host.rounds().is_empty() && host.llm_rounds().is_empty() { return; }
        thread::sleep(Duration::from_micros(200));
    }
    panic!("host did not become idle at {now}");
}
#[cfg(feature = "sqlite")]
fn wait_head(host: &mut Host, handle: Handle, now: u64) -> i64 {
    for _ in 0..400 {
        host.step(now);
        if let Some(head) = host.archive().head(Some(handle)) { return head; }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("no archived head for handle");
}

fn assert_sleep_receipt(items: &[Value]) {
    let output = items
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "c1")
        .and_then(|item| item["output"].as_str())
        .expect("the tg receipt is the paired function output");
    let receipt: Value = serde_json::from_str(output).expect("the tg receipt is JSON text");
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["id"], "T2");
    assert_eq!(receipt["deferred"], true);
    assert_eq!(receipt["at_ms"], 1800);
}

#[test]
fn tg_sleep_from_ring1_management_creates_a_deferred_one_shot_and_stops_the_source() {
    let mut trigger = external_json("sleeper", "functions");
    trigger["slot"] = json!(0);
    trigger["ring"] = json!("supervisor");
    trigger["management"] = json!(true);
    trigger["limits"]["max_fires"] = json!(10);
    let transport = ScriptedTransport::new(vec![
        vec![tg_sleep("c1", 800), text("PARENT_OUTPUT"), completed()],
        vec![text("CHILD_OUTPUT"), completed()],
    ]);
    let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
    let parent = handles[0];
    assert_eq!(host.kernel().ring(parent), Some(Ring::Supervisor));
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "sleeper".into() }, NOW), 1);
    settle_host(&mut host, NOW);
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only the parent round has sent so far");
    assert_eq!(host.kernel().state(parent).unwrap().status(), Status::Revoked, "sleep stops the source fire without retiring it");
    let child = host.harness().resolve("T2").expect("the deferred child id exists");
    let state = host.kernel().state(child).expect("the child activated on commit");
    assert_eq!(state.status(), Status::Running);
    let cfg = host.kernel().config(child).expect("child config").clone();
    assert_eq!(cfg.source.kind, SourceKind::Once);
    assert_eq!(cfg.source.at_ms, Some(1800), "now_ms=1000 plus 800ms");
    assert_eq!(cfg.limits.max_fires, Some(1));
    assert_eq!(cfg.context.anchor, "self");
    #[cfg(feature = "sqlite")]
    {
        let head = wait_head(&mut host, parent, NOW);
        let items: Vec<Value> = host.archive().prefix(head).unwrap().items().cloned().collect();
        assert_sleep_receipt(&items);
    }
    // Before the deadline there is no child request.
    let almost = NOW + 799_000;
    host.step(almost);
    settle_host(&mut host, almost);
    assert_eq!(transport.requests().len(), 1, "+799ms is still asleep");
    // At the deadline the one-shot fires exactly once, on the committed self
    // prefix (which contains the parent output and no previous clock line).
    let due = NOW + 800_000;
    host.step(due);
    settle_host(&mut host, due);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2, "exactly one wake-up round");
    assert_sleep_receipt(&requests[1].input);
    let child_text = request_text(&requests[1]);
    assert!(child_text.contains("PARENT_OUTPUT"), "child reads its committed self prefix: {child_text}");
    assert_eq!(child_text.matches("[HR_CLOCK]").count(), 1);
    assert!(child_text.contains("[HR_CLOCK] now_ms=1800"));
    assert!(!child_text.contains("now_ms=1000"), "parent's volatile clock was not committed into the child prefix");
    let state = host.kernel().state(child).expect("child still exists");
    assert_eq!(state.status(), Status::Exhausted, "one-shot completes with no Grace round");
    assert_eq!(state.fires(), 1);
    assert_eq!(host.kernel().state(parent).unwrap().status(), Status::Revoked);
    assert_eq!(host.kernel().state(parent).unwrap().fires(), 1);
    host.step(due + 1_000_000);
    settle_host(&mut host, due + 1_000_000);
    assert_eq!(transport.requests().len(), 2, "no second fire and no Grace");
}

#[test]
fn tg_sleep_is_exposed_only_to_ring0_and_management_enabled_ring1() {
    for (case, ring, management) in [("ring2", "reactor", false), ("ring1-default", "supervisor", false)] {
        let mut trigger = external_json("sleep-refused", "functions");
        trigger["slot"] = json!(0);
        trigger["ring"] = json!(ring);
        if management { trigger["management"] = json!(true); }
        let transport = ScriptedTransport::new(vec![vec![tg_sleep("c1", 500), completed()]]);
        let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
        let parent = handles[0];
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "sleep-refused".into() }, NOW), 1, "{case}");
        settle_host(&mut host, NOW);
        assert_eq!(transport.requests().len(), 1, "{case}: one parent round only");
        assert!(host.live_handles().iter().all(|h| host.trigger_label(*h) != "T2"), "{case}: no new Trigger");
        let state = host.kernel().state(parent).unwrap();
        assert_eq!(state.status(), Status::Exhausted, "{case}: source was not stopped by sleep");
        assert_eq!(state.fires(), 1, "{case}: source only fired its own round");
        let refused = host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::Other("intent.refused".to_owned())).count();
        assert!(refused >= 1, "{case}: the ring refusal is explicit");
        assert_eq!(host.bus().snapshot(0).iter().filter(|event| event.kind == EventKind::RoundCommitted).count(), 1, "{case}: the parent round still commits");
    }
}

#[test]
fn tg_sleep_invalid_delays_are_explicit_refusals_with_no_side_effects() {
    let mut trigger = external_json("sleep-invalid", "functions");
    trigger["slot"] = json!(0);
    trigger["ring"] = json!("system");
    trigger["limits"]["max_fires"] = json!(1);
    let transport = ScriptedTransport::new(vec![vec![
        tg_line("c0", "sleep 0"),
        tg_line("c1", "sleep -1"),
        tg_line("c2", "sleep 3600001"),
        tg_line("c3", "sleep 1.5"),
        tg_line("c4", "sleep 1e3"),
        tg_line("c5", "sleep 0x10"),
        completed(),
    ]]);
    let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
    let parent = handles[0];
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "sleep-invalid".into() }, NOW), 1);
    settle_host(&mut host, NOW);
    assert_eq!(transport.requests().len(), 1);
    assert!(host.live_handles().iter().all(|h| host.trigger_label(*h) != "T2"));
    assert_eq!(host.kernel().state(parent).unwrap().status(), Status::Exhausted);
    assert_eq!(host.kernel().state(parent).unwrap().fires(), 1);
    let committed = host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundCommitted).count();
    assert_eq!(committed, 1);
    host.step(NOW + 1_000_000);
    settle_host(&mut host, NOW + 1_000_000);
    assert_eq!(transport.requests().len(), 1, "no deferred wake from rejected syntax");
}

#[test]
fn tg_sleep_stream_failure_retires_the_pending_child_and_leaves_no_ghost_round() {
    let mut rig = Rig::new(vec![vec![tg_sleep("c1", 500), Step::Event(TransportEvent::Failed { error: "stream broke".into() })]], NOW);
    let mut config = model(Protocol::Functions);
    config.limits.max_fires = Some(5);
    let parent = rig.register(0, Ring::System, config);
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, NOW), 1);
    rig.settle_at(NOW);
    assert_eq!(rig.transport.requests().len(), 1, "only the parent stream started");
    assert_eq!(rig.events(&EventKind::RoundAborted).len(), 1);
    assert_eq!(rig.events(&EventKind::RoundCommitted).len(), 0);
    assert!(rig.host.live_handles().iter().all(|h| rig.host.trigger_label(*h) != "T2"), "failed commit did not leave a live child");
    let due = NOW + 500_000;
    rig.host.step(due);
    rig.settle_at(due);
    assert_eq!(rig.transport.requests().len(), 1, "the retired reservation never fires");
    assert_eq!(rig.events(&EventKind::RoundStarted).len(), 1, "no ghost round starts");
    // Confirm the parent's own fire was withdrawn by the command that ran
    // while the stream was open, and no Grace follows the aborted round.
    assert_eq!(rig.host.kernel().state(parent).unwrap().status(), Status::Revoked);
}

#[test]
fn reincarnation_cannot_detach_a_sleep_child_from_the_parent_commit() {
    for commit in [false, true] {
        let end = if commit {
            completed()
        } else {
            Step::Event(TransportEvent::Failed { error: "parent stream failed".into() })
        };
        let mut rig = Rig::new(vec![
            vec![
                tg_sleep("c1", 500),
                tg_line("c2", r#"reincarnate T2 {"input":{"blocks":[{"text":"replacement"}]}}"#),
                text("PARENT_OUTPUT"),
                end,
            ],
            vec![text("CHILD_OUTPUT"), completed()],
        ], NOW);
        let parent = rig.register(0, Ring::System, model(Protocol::Functions));
        for right in ["reincarnate", "write"] {
            rig.host.allow_root(parent, parent, right).unwrap();
        }
        assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, NOW), 1);
        rig.settle_at(NOW);
        assert_eq!(rig.events(&EventKind::RoundCommitted).len(), usize::from(commit));
        assert_eq!(rig.events(&EventKind::RoundAborted).len(), usize::from(!commit));
        // A one-shot is no longer addressable after it exhausts its fire.
        let child = rig.host.harness().resolve("T2");
        assert_eq!(child.is_ok(), commit);
        assert!(rig.host.harness().resolve("T2.2").is_err());
        let due = NOW + 500_000;
        rig.host.step(due);
        rig.settle_at(due);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), if commit { 2 } else { 1 });
        if commit {
            let state = rig.host.kernel().state(child.unwrap()).unwrap();
            assert_eq!(state.fires(), 1);
            assert_eq!(state.status(), Status::Exhausted);
            assert!(request_text(&requests[1]).contains("PARENT_OUTPUT"));
            assert!(requests[1].input.iter().any(|item| {
                item["type"] == "function_call_output" && item["call_id"] == "c2"
                    && item["output"].as_str().is_some_and(|s| s.contains("Capacity"))
            }));
        }
    }
}

#[cfg(feature = "sqlite")]
#[path = "notice_tests/handoff.rs"]
mod handoff;

#[test]
fn tg_sleep_commit_fault_is_refused_before_any_effect() {
    let mut rig = Rig::new(vec![vec![tg_sleep("c1", 250), tg_line("renew2", "+"), text("NOT_COMMITTED"), completed()]], NOW);
    let mut config = model(Protocol::Functions);
    config.limits.max_fires = Some(5);
    let parent = rig.register(0, Ring::System, config);
    rig.host.harness_mut().inject_fault(Some(hyperreactor_kernel::harness::HarnessFault::Commit));
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, NOW), 1);
    rig.settle_at(NOW);
    rig.host.harness_mut().inject_fault(None);
    assert_eq!(rig.transport.requests().len(), 1);
    assert!(rig.host.live_handles().iter().all(|h| rig.host.trigger_label(*h) != "T2"), "commit fault created no child");
    assert_eq!(rig.host.kernel().state(parent).unwrap().status(), Status::Running, "source fire was not stopped before the refusal");
    rig.host.step(NOW + 250_000);
    rig.settle_at(NOW + 250_000);
    assert_eq!(rig.transport.requests().len(), 1, "no deferred wake after the refusal");
}

fn renewing_rounds(count: usize) -> Vec<Vec<Step>> {
    (0..count).map(|i| vec![tg_line(&format!("renew{i}"), "+"), completed()]).collect()
}
fn periodic(mode: RenewMode, max_fires: Option<u32>, expiry: Option<u64>) -> TriggerConfig {
    let mut config = model(Protocol::Functions);
    config.source.kind = SourceKind::Periodic;
    config.source.external = None;
    config.source.period_ms = Some(1_000);
    config.source.first_ms = Some(NOW / 1_000);
    config.limits.max_fires = max_fires;
    config.limits.expires_at_us = expiry;
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.lifecycle.renew_mode = mode;
    config
}
fn tick(rig: &mut Rig, now: u64) {
    rig.host.step(now);
    rig.settle_at(now);
}

#[test]
fn grace_reminder_is_only_in_actual_grace_rounds_for_all_three_protocols() {
    for protocol in [Protocol::Functions, Protocol::Compact, Protocol::Symbols] {
        let name = format!("{protocol:?}");
        let mut rig = Rig::new(vec![vec![completed()], vec![completed()]], NOW);
        let mut config = model(protocol);
        config.limits.max_fires = Some(100);
        if protocol == Protocol::Symbols {
            config.input.tools.tail = vec!["symbols".to_owned()];
            rig.host.kernel_mut().define_tool(
                "symbols",
                Offer::Symbol { code: 'a', action: Action::Click { x: 5, y: 6 }, label: "click".to_owned() },
            );
        }
        let handle = rig.register(0, Ring::Reactor, config);
        assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, NOW), 1, "{name}");
        rig.settle_at(NOW);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), 2, "{name}: exactly normal then one Grace round");
        assert!(!request_wire(&requests[0]).contains("[SYS_GRACE]"), "{name}: normal round has no anti-mis-stop text");
        let grace = request_wire(&requests[1]);
        assert!(grace.contains("[SYS_GRACE]"), "{name}: actual Grace request carries the reminder");
        assert_eq!(grace.matches("[SYS_GRACE]").count(), 1, "{name}: one reminder line only");
        for needle in [
            "only confirmation round",
            "automatically stops",
            "tg stop",
            "otherwise continue with an action or renew",
            "Renew does not add fires or lifetime",
        ] {
            assert!(grace.contains(needle), "{name}: missing {needle:?} in {grace}");
        }
        assert!(grace.contains("[HR_CLOCK]"), "{name}: clock still present on Grace");
        // A second silence after Grace ends the instance: no third request.
        rig.settle_at(NOW);
        assert_eq!(rig.transport.requests().len(), 2, "{name}: no second Grace");
        let finished = rig.events(&EventKind::RoundFinished);
        assert_eq!(finished.len(), 2, "{name}: two finished rounds");
        assert!(finished.iter().all(|event| event.trigger == Some(handle)));
        #[cfg(feature = "sqlite")]
        {
            // The committed node never saved the volatile reminder or clock.
            let head = wait_head(&mut rig.host, handle, NOW);
            let items: Vec<Value> = rig.host.archive().prefix(head).unwrap().items().cloned().collect();
            let history = serde_json::to_string(&items).unwrap();
            assert!(!history.contains("[SYS_GRACE]"), "{name}: Grace reminder leaked into history");
            assert!(!history.contains("[HR_CLOCK]"), "{name}: clock leaked into history");
        }
    }
}

#[test]
fn explicit_tg_stop_does_not_run_or_inject_a_grace_round() {
    let mut rig = Rig::new(vec![vec![tg_line("stop1", "stop T1"), completed()]], NOW);
    let mut config = model(Protocol::Functions);
    config.limits.max_fires = Some(100);
    let handle = rig.register(0, Ring::System, config);
    assert_eq!(rig.host.deliver(Event::ExternalChannel { channel: "*".into() }, NOW), 1);
    rig.settle_at(NOW);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1, "explicit stop avoids the Grace round");
    assert!(!request_wire(&requests[0]).contains("[SYS_GRACE]"), "the stop round itself is normal");
    assert_eq!(rig.host.kernel().state(handle).unwrap().status(), Status::Revoked);
    rig.host.step(NOW + 10_000_000);
    rig.settle_at(NOW + 10_000_000);
    assert_eq!(rig.transport.requests().len(), 1, "no later Grace after explicit stop");
}

#[test]
fn grace_round_suppresses_the_periodic_aging_warning() {
    let mut rig = Rig::new(vec![vec![completed()], vec![completed()]], NOW);
    let handle = rig.register(0, Ring::Reactor, periodic(RenewMode::Explicit, Some(2), Some(FAR)));
    tick(&mut rig, NOW);
    rig.settle_at(NOW);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2);
    let normal = request_text(&requests[0]);
    let grace = request_text(&requests[1]);
    assert!(normal.contains("[TG_AGING]"), "the first normal periodic round is already near its max_fires: {normal}");
    assert!(!normal.contains("[SYS_GRACE]"));
    assert!(grace.contains("[SYS_GRACE]"), "the second is the real confirmation round");
    assert!(!grace.contains("[TG_AGING]"), "Grace never carries an aging warning: {grace}");
    assert_eq!(grace.matches("[SYS_GRACE]").count(), 1);
    assert_eq!(grace.matches("[HR_CLOCK]").count(), 1);
    assert!(rig.host.kernel().state(handle).is_none_or(|state| state.status() != Status::Running));
}

#[test]
fn periodic_max_fires_5_warns_only_after_two_completed_rounds_with_explicit_advice() {
    let mut rig = Rig::new(renewing_rounds(5), NOW);
    let handle = rig.register(0, Ring::Reactor, periodic(RenewMode::Explicit, Some(5), Some(FAR)));
    for round in 0..5u64 {
        let now = NOW + round * 1_000_000;
        tick(&mut rig, now);
        assert_eq!(rig.transport.requests().len() as u64, round + 1, "round {} fires", round + 1);
        let text = request_text(&rig.transport.requests()[round as usize]);
        assert_eq!(text.matches("[HR_CLOCK]").count(), 1, "round {} one volatile clock", round + 1);
        if round < 2 {
            assert!(!text.contains("[TG_AGING]"), "first two rounds carry no aging warning: {text}");
        } else {
            let expected = format!("fires={}/5 remaining={}", round, 5 - round);
            assert_eq!(text.matches("[TG_AGING]").count(), 1, "round {} one aging line (not persisted from earlier): {text}", round + 1);
            assert!(text.contains("[TG_AGING] id=T1"), "round {}: {text}", round + 1);
            assert!(text.contains(&expected), "round {} expected {expected}: {text}", round + 1);
            assert!(text.contains("ttl_ms="), "round {} has real TTL: {text}", round + 1);
            assert!(text.contains("tg extend/reincarnate/new"), "explicit mode suggests permitted extension paths: {text}");
            assert!(text.contains("Current renew does not add max_fires or TTL"), "explicit mode does not promise renew adds fires/TTL: {text}");
        }
    }
    assert_eq!(rig.host.kernel().state(handle).unwrap().status(), Status::Exhausted);
    assert!(rig.events(&EventKind::RoundAborted).is_empty());
}

#[test]
fn periodic_ttl_warning_appears_at_the_3000ms_boundary_and_decreases() {
    let expiry = NOW + 5_000_000;
    let mut rig = Rig::new(renewing_rounds(7), NOW);
    let handle = rig.register(0, Ring::Reactor, periodic(RenewMode::Explicit, Some(100), Some(expiry)));
    for round in 0..5u64 {
        let now = NOW + round * 1_000_000;
        tick(&mut rig, now);
        let text = request_text(&rig.transport.requests()[round as usize]);
        if round < 2 {
            assert!(!text.contains("[TG_AGING]"), "ttl >3000ms has no warning: {text}");
        } else {
            let ttl = 5000 - round * 1000;
            assert_eq!(text.matches("[TG_AGING]").count(), 1);
            assert!(text.contains(&format!("ttl_ms={ttl}")), "round {} expected ttl_ms={ttl}: {text}", round + 1);
            assert!(text.contains(&format!("fires={}/100 remaining={}", round, 100 - round)), "round {}: {text}", round + 1);
        }
    }
    assert_eq!(rig.transport.requests().len(), 5, "expiry stops further rounds at exactly the deadline");
    rig.host.step(expiry);
    rig.settle_at(expiry);
    assert_eq!(rig.transport.requests().len(), 5, "expired Trigger emits no warning and no round");
    assert_ne!(rig.host.kernel().state(handle).unwrap().status(), Status::Running);
}

#[test]
fn used_pct_threshold_is_independent_and_auto_advice_says_no_renewal_is_needed() {
    let mut config = HostConfig::default();
    config.notices.aging_fire_remaining = 0;
    config.notices.aging_fire_used_pct = 75;
    let mut rig = Rig::new_with_config(renewing_rounds(5), NOW, config);
    rig.register(0, Ring::Reactor, periodic(RenewMode::Auto, Some(5), Some(FAR)));
    for round in 0..5u64 {
        let now = NOW + round * 1_000_000;
        tick(&mut rig, now);
        let text = request_text(&rig.transport.requests()[round as usize]);
        if round < 4 {
            assert!(!text.contains("[TG_AGING]"), "used {round}/5 is below 75%: {text}");
        } else {
            assert_eq!(text.matches("[TG_AGING]").count(), 1);
            assert!(text.contains("fires=4/5 remaining=1"));
            assert!(text.contains("No renewal is needed"), "auto mode says renewal is unnecessary: {text}");
            assert!(text.contains("stops automatically"), "auto mode explains automatic stop: {text}");
            assert!(!text.contains("use a permitted tg extend/reincarnate/new"), "auto advice differs from explicit");
        }
    }
}

#[test]
fn configured_fire_remaining_and_ttl_thresholds_change_host_round_notices() {
    // Raising `aging_fire_used_pct` to 100 disables only the percentage arm;
    // the configured remaining=1 arm must stay silent until the last round.
    let mut remaining_policy = HostConfig::default();
    remaining_policy.notices.aging_fire_remaining = 1;
    remaining_policy.notices.aging_fire_used_pct = 100;
    remaining_policy.notices.aging_ttl_ms = 0;
    let mut rig = Rig::new_with_config(renewing_rounds(5), NOW, remaining_policy);
    rig.register(
        0,
        Ring::Reactor,
        periodic(RenewMode::Explicit, Some(5), Some(FAR)),
    );
    for round in 0..5u64 {
        let now = NOW + round * 1_000_000;
        tick(&mut rig, now);
        assert_eq!(
            rig.transport.requests().len() as u64,
            round + 1,
            "round {} fires",
            round + 1
        );
        let text = request_text(&rig.transport.requests()[round as usize]);
        if round < 4 {
            assert!(
                !text.contains("[TG_AGING]"),
                "configured remaining=1 stays silent at round {}: {text}",
                round + 1
            );
        } else {
            assert_eq!(
                text.matches("[TG_AGING]").count(),
                1,
                "one aging line at round 5: {text}"
            );
            assert!(
                text.contains("fires=4/5 remaining=1"),
                "remaining=1 threshold fires at round 5: {text}"
            );
            assert!(
                text.contains("ttl_ms="),
                "far expiry renders a real TTL: {text}"
            );
        }
    }

    // A 500ms threshold replaces the default 3000ms one: 2500ms left at round 3
    // is silent, and the inclusive 500ms boundary warns on round 5.
    let mut ttl_policy = HostConfig::default();
    ttl_policy.notices.aging_fire_remaining = 0;
    ttl_policy.notices.aging_fire_used_pct = 100;
    ttl_policy.notices.aging_ttl_ms = 500;
    let mut rig = Rig::new_with_config(renewing_rounds(5), NOW, ttl_policy);
    rig.register(
        0,
        Ring::Reactor,
        periodic(RenewMode::Explicit, Some(100), Some(NOW + 4_500_000)),
    );
    for round in 0..5u64 {
        let now = NOW + round * 1_000_000;
        tick(&mut rig, now);
        assert_eq!(
            rig.transport.requests().len() as u64,
            round + 1,
            "round {} fires",
            round + 1
        );
        let text = request_text(&rig.transport.requests()[round as usize]);
        if round < 4 {
            assert!(
                !text.contains("[TG_AGING]"),
                "ttl >500ms stays silent at round {}: {text}",
                round + 1
            );
        } else {
            assert_eq!(
                text.matches("[TG_AGING]").count(),
                1,
                "one aging line at round 5: {text}"
            );
            assert!(
                text.contains("ttl_ms=500"),
                "inclusive 500ms threshold: {text}"
            );
            assert!(
                text.contains("fires=4/100 remaining=96"),
                "ttl-only warning carries fire counts: {text}"
            );
        }
    }
}

fn periodic_json(ring: &str, mode: &str, max_fires: u32, root_grants: Vec<Value>) -> Value {
    json!({
        "slot": 0,
        "ring": ring,
        "rights": ["fire","hid","tts","hud","virtual","commit","revoke","renew","condition","message","frequency","capture","view","inference","signal","run","delegate_frame"],
        "root_grants": root_grants,
        "source": {"kind": "periodic", "period_ms": 1000, "first_ms": 2000},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {"blocks": [{"kind": "text", "text": "periodic aging task"}], "tools": {"core": true, "tail": []}},
        "limits": {"max_fires": max_fires, "expires_at_us": FAR, "budget": {"rpm_class": "reserved"}},
        "output": {"actions": ["click"]},
        "lifecycle": {"renew_mode": mode}
    })
}
fn root_write(grants: &[(&str, &str)]) -> Vec<Value> {
    grants.iter().map(|(holder, right)| json!({"holder": holder, "target": "self", "right": right})).collect()
}

#[test]
fn authorized_extend_changes_the_next_round_threshold_and_removes_the_warning() {
    let trigger = periodic_json("system", "explicit", 5, root_write(&[("self", "write:limits.max_fires")]));
    let transport = ScriptedTransport::new(vec![
        vec![tg_line("r1", "+"), completed()],
        vec![tg_line("r2", "+"), completed()],
        vec![tg_line("ext", "extend T1 {\"limits\":{\"max_fires\":10}}"), tg_line("r3", "+"), completed()],
        vec![tg_line("r4", "+"), completed()],
    ]);
    let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
    let handle = handles[0];
    let t0 = NOW + 1_000_000;
    for round in 0..4u64 {
        let now = t0 + round * 1_000_000;
        host.step(now);
        settle_host(&mut host, now);
        assert_eq!(transport.requests().len() as u64, round + 1, "round {} started", round + 1);
    }
    let requests = transport.requests();
    let third = request_text(&requests[2]);
    let fourth = request_text(&requests[3]);
    assert!(third.contains("[TG_AGING] id=T1 fires=2/5 remaining=3"), "round3 still sees old limits: {third}");
    assert!(!fourth.contains("[TG_AGING]"), "after extend max_fires=10 the warning disappears: {fourth}");
    assert!(fourth.contains("periodic aging task"));
    let cfg = host.kernel().config(handle).unwrap().clone();
    assert_eq!(cfg.limits.max_fires, Some(10));
    assert_eq!(host.kernel().state(handle).unwrap().status(), Status::Running);
}

#[test]
fn unauthorized_extend_is_refused_and_the_explicit_warning_remains() {
    let trigger = periodic_json("system", "explicit", 5, Vec::new());
    let transport = ScriptedTransport::new(vec![
        vec![tg_line("r1", "+"), completed()],
        vec![tg_line("r2", "+"), completed()],
        vec![tg_line("ext", "extend T1 {\"limits\":{\"max_fires\":10}}"), tg_line("r3", "+"), completed()],
        vec![tg_line("r4", "+"), completed()],
    ]);
    let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
    let handle = handles[0];
    let t0 = NOW + 1_000_000;
    for round in 0..4u64 {
        let now = t0 + round * 1_000_000;
        host.step(now);
        settle_host(&mut host, now);
    }
    let requests = transport.requests();
    let fourth = request_text(&requests[3]);
    assert!(fourth.contains("[TG_AGING] id=T1 fires=3/5 remaining=2"), "unauthorized extend did not loosen the live limits: {fourth}");
    assert_eq!(host.kernel().config(handle).unwrap().limits.max_fires, Some(5));
    let refused = host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::Other("intent.refused".to_owned())).count();
    assert!(refused >= 1, "the unauthorized extend was explicitly refused");
}

#[test]
fn two_periodic_triggers_keep_their_aging_notices_isolated_by_id() {
    let mut rig = Rig::new(renewing_rounds(12), NOW);
    let first = rig.register(0, Ring::Reactor, periodic(RenewMode::Explicit, Some(5), Some(FAR)));
    let second = rig.register(1, Ring::Reactor, periodic(RenewMode::Explicit, Some(9), Some(FAR)));
    assert_ne!(first, second);
    for round in 0..7u64 {
        let now = NOW + round * 1_000_000;
        let before = rig.transport.requests().len();
        tick(&mut rig, now);
        let requests = rig.transport.requests();
        let texts: Vec<String> = requests[before..].iter().map(request_text).collect();
        assert_eq!(texts.len(), if round < 5 { 2 } else { 1 }, "tick {} starts the non-exhausted triggers", round + 1);
        let t1: Vec<&String> = texts.iter().filter(|t| t.contains("id=T1")).collect();
        let t2: Vec<&String> = texts.iter().filter(|t| t.contains("id=T2")).collect();
        if round < 2 {
            assert!(t1.is_empty() && t2.is_empty(), "first two rounds of both Triggers are quiet");
        } else if round < 5 {
            assert_eq!(t1.len(), 1, "tick {}: T1 warns once", round + 1);
            assert!(t1[0].contains(&format!("fires={}/5 remaining={}", round, 5 - round)), "{}", t1[0]);
            assert!(t1[0].contains("id=T1"));
            assert!(t2.is_empty(), "T1's warning never appears in T2's request: {texts:?}");
        } else {
            assert!(t1.is_empty(), "T1 is exhausted and has no request");
            if round == 5 {
                assert!(t2.is_empty(), "T2 at used 5/9 is still above remaining 3? no: remaining 4 >3");
            } else {
                assert_eq!(t2.len(), 1, "tick {}: T2 warns when its own remaining reaches 3", round + 1);
                assert!(t2[0].contains("fires=6/9 remaining=3"), "{}", t2[0]);
            }
        }
    }
}

#[test]
fn reincarnating_a_warned_periodic_trigger_resets_the_aging_count_for_the_new_generation() {
    let trigger = periodic_json("system", "explicit", 5, root_write(&[("self", "write:limits.max_fires"), ("self", "reincarnate")]));
    let mut scripts = vec![
        vec![tg_line("r1", "+"), completed()],
        vec![tg_line("r2", "+"), completed()],
        vec![tg_line("reinc", "reincarnate T1 {\"limits\":{\"max_fires\":5}}"), completed()],
    ];
    scripts.extend(renewing_rounds(6));
    let transport = ScriptedTransport::new(scripts);
    let (mut host, handles) = boot_doc(doc_with_triggers(vec![trigger]), transport.clone(), NOW);
    let old = handles[0];
    let t0 = NOW + 1_000_000;
    for round in 0..3u64 {
        let now = t0 + round * 1_000_000;
        host.step(now);
        settle_host(&mut host, now);
    }
    let requests = transport.requests();
    assert!(requests.len() >= 3, "three old-generation requests by round3");
    assert!(request_text(&requests[2]).contains("[TG_AGING] id=T1 fires=2/5 remaining=3"));
    let new = host.harness().resolve("T1.2").expect("reincarnated generation exists");
    assert!(!host.live_handles().contains(&old) || host.kernel().state(old).is_none(), "old generation is retired");
    let cfg = host.kernel().config(new).expect("new generation config");
    assert_eq!(cfg.limits.max_fires, Some(5));
    assert_eq!(cfg.source.kind, SourceKind::Periodic);
    // Any round the new generation emitted in the same step (first_ms already
    // reached) starts from fires=0; the first new request carries no warning.
    let after_reinc = requests.len();
    assert!(after_reinc >= 3);
    // The immediate post-reincarnate round (if any) is the new generation's
    // first fire: no warning. Requests 0..3 are the three old-generation ones.
    for req in &requests[3..] {
        let text = request_text(req);
        assert!(!text.contains("[TG_AGING]"), "new generation first fire has no aging warning: {text}");
    }
    // Advance the new generation to its third request: its own fires=2/5.
    for round in 0..4u64 {
        let now = t0 + (3 + round) * 1_000_000;
        host.step(now);
        settle_host(&mut host, now);
        let all = transport.requests();
        if let Some(last) = all.last() {
            let text = request_text(last);
            if text.contains("[TG_AGING]") {
                assert!(text.contains("[TG_AGING] id=T1.2 fires=2/5 remaining=3"), "recomputed new-generation counts: {text}");
                assert!(!text.contains("id=T1 "), "no old id leaks into the new generation: {text}");
                return;
            }
        }
    }
    panic!("new generation never reached its own third-request aging threshold; requests so far: {}", transport.requests().len());
}

#[test]
fn notice_config_is_a_host_policy_section_with_defaults_not_a_trigger_leaf() {
    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"page.html"},"panel":{"port":0},"tools":{"enabled":false},"notices":{"aging_fire_remaining":1,"aging_fire_used_pct":50,"aging_ttl_ms":500}}"#,
        NOW,
    )
    .expect("host notices are accepted through the formal check");
    assert_eq!(config.notices.aging_fire_remaining, 1);
    assert_eq!(config.notices.aging_fire_used_pct, 50);
    assert_eq!(config.notices.aging_ttl_ms, 500);
    assert_eq!(HostConfig::default().notices, hyperreactor_kernel::host::notices::NoticeConfig::default());
    // Unknown policy keys are refused; a Trigger leaf named notices is not
    // part of the contract and cannot bypass host policy the model may edit.
    assert!(HostConfig::check(r#"{"device":{"url":"page.html"},"panel":{"port":0},"tools":{"enabled":false},"notices":{"evil":1}}"#, NOW).is_err());
    let mut leaf = TriggerConfig::default().to_value();
    leaf["notices"] = json!({"aging_fire_remaining": 999});
    assert!(TriggerConfig::from_value(&leaf).is_err(), "notices is not an editable Trigger field");
}

#[test]
fn expired_finite_ttl_with_fire_threshold_due_is_silent_at_and_after_expiry() {
    use hyperreactor_kernel::host::notices::{NoticeConfig, aging_for};
    let expiry = 10_100_000u64;
    let policy = NoticeConfig::default();
    let config = periodic(RenewMode::Explicit, Some(5), Some(expiry));
    let state = TriggerState::new(StateParts { fires: 3, status: Status::Running, ..Default::default() });
    let before = aging_for(Some(&config), Some(&state), false, Some(expiry - 1), "T1", &policy)
        .expect("1us before finite expiry still warns when fire threshold is due");
    assert!(before.contains("fires=2/5 remaining=3"), "{before}");
    assert!(before.contains("ttl_ms=0"), "one remaining microsecond floors to ttl_ms=0: {before}");
    assert!(!before.contains("ttl_ms=none"), "finite expiry must not be rendered as no TTL: {before}");
    for now in [expiry, expiry + 1, expiry + 1_000_000] {
        assert!(
            aging_for(Some(&config), Some(&state), false, Some(now), "T1", &policy).is_none(),
            "at/after finite expiry (now={now}) the public aging_for contract must be silent even though remaining=3 is due"
        );
    }
    // used>=75% can be due independently of the remaining threshold; it still
    // cannot bypass an already-reached finite expiry.
    let pct_policy = NoticeConfig { aging_fire_remaining: 0, aging_fire_used_pct: 75, aging_ttl_ms: 3000 };
    let pct_config = periodic(RenewMode::Explicit, Some(10), Some(expiry));
    let pct_state = TriggerState::new(StateParts { fires: 9, status: Status::Running, ..Default::default() });
    let before = aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry - 1), "T9", &pct_policy)
        .expect("used 80% with 1us TTL warns before expiry");
    assert!(before.contains("fires=8/10 remaining=2 ttl_ms=0"), "{before}");
    assert!(aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry), "T9", &pct_policy).is_none(), "at expiry must be silent");
    assert!(aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry + 1), "T9", &pct_policy).is_none(), "after expiry must be silent");
}
