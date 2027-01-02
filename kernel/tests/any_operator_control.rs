//! W5-3 black-box control-plane tests over the real loopback socket.
//!
//! The Host uses the in-process RecordingDevice and synthetic candidates/model
//! caller; no Provider, browser, Chrome, or external network is contacted.
//! Only the fresh Candidate snapshots and explicitly registered External caller
//! stand in for real device and model input.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::Candidate,
    contract::config::{ExternalSpec, RpmClass, SourceKind, TargetKind},
    contract::TriggerConfig,
    host::{
        Host, HostDeps, ManualClock, config::HostConfig,
        program::tools::task_hash,
        testing::{ActScript, RecordingDevice, scene},
    },
    obs::EventKind,
    operator::{
        MAX_OPERATOR_BODY_BYTES, OPERATOR_PATH, OperatorRuntime, OperatorStartError,
        read_operator_token_file,
    },
    targets::{QuarantineReason, Scene, TaskKey},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const NOW: u64 = 2_000_000;
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WRONG_TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

struct OperatorWorld {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    caller: Handle,
}

fn candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            object_id: 1, kind: "button".to_owned(), label: "Go".to_owned(),
            x: 100, y: 100, w: 40, h: 20, selected: false, generation: 1,
        },
        Candidate {
            object_id: 2, kind: "button".to_owned(), label: "Stop".to_owned(),
            x: 300, y: 200, w: 40, h: 20, selected: false, generation: 1,
        },
    ]
}

impl OperatorWorld {
    fn new() -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/operator", 1, 1)));
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        for rule in [
            hyperreactor_kernel::security::Rule::TargetIdentity,
            hyperreactor_kernel::security::Rule::HitTestMissing,
            hyperreactor_kernel::security::Rule::HitTestFailed,
            hyperreactor_kernel::security::Rule::UnidentifiedTarget,
        ] {
            config.security.policy.set(rule, hyperreactor_kernel::security::Mode::Off);
        }
        let mut deps = HostDeps::new(device.clone());
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::try_new(config, deps).expect("synthetic headless host starts");
        let mut caller = TriggerConfig::default();
        caller.source.kind = SourceKind::External;
        caller.source.external = Some(ExternalSpec { channel: "caller".to_owned() });
        caller.target.kind = TargetKind::Llm;
        caller.limits.budget.rpm_class = RpmClass::Shared;
        caller.limits.expires_at_us = Some(u64::MAX / 2);
        let caller = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(caller), NOW).expect("synthetic caller registers");
        for _ in 0..500 {
            if host.scene().observed { break; }
            host.step(NOW);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "recording device observed initial scene");
        let items = candidates();
        host.tools_mut().set_candidates(&items, Scene { namespace: 0, epoch: 1 }, clock.now(), 1.0);
        Self { host, device, clock, caller }
    }

    fn turn(&mut self) -> hyperreactor_kernel::Turn {
        self.host.kernel_mut().trigger(
            self.caller,
            Event::ExternalChannel { channel: "caller".to_owned() },
            self.clock.now(),
            || true,
        ).expect("caller turn starts")
    }

    fn step(&mut self) {
        let now = self.clock.advance(1_000);
        self.host.step(now);
    }

    fn task(&self, name: &str) -> TaskKey {
        TaskKey { scope: 0, id: task_hash(name) }
    }

    /// One explicit synthetic caller invocation of the real `any` tool.
    fn send_any(&mut self, task: &str) -> TaskKey {
        self.send_any_args(task, json!({"task": task, "count": 1, "selector": {"ids": [1]}}))
    }

    /// The same explicit invocation without a member-filtering selector.
    /// Used after a Consumed resolution to let the ledger choose its next
    /// eligible member; ids:[1] alone would only offer the consumed member.
    fn send_any_unfiltered(&mut self, task: &str) -> TaskKey {
        self.send_any_args(task, json!({"task": task, "count": 1}))
    }

    fn send_any_args(&mut self, task: &str, args: Value) -> TaskKey {
        let turn = self.turn();
        let now = self.clock.now();
        let call = self.host.signal_tool("any", &turn, args, now + 1);
        assert!(call.is_some(), "the any tool accepts the synthetic caller");
        assert!(pump_until(self, |world| world.host.rounds().is_empty()), "tool round settles");
        self.host.kernel_mut().fail(turn);
        self.task(task)
    }
}

fn pump_until(world: &mut OperatorWorld, mut done: impl FnMut(&OperatorWorld) -> bool) -> bool {
    for _ in 0..800 {
        if done(world) { return true; }
        world.step();
        thread::sleep(Duration::from_millis(1));
    }
    done(world)
}

fn events(host: &Host, name: &str) -> Vec<Value> {
    host.bus().snapshot(0).into_iter()
        .filter(|event| event.kind == EventKind::Other(name.to_owned()))
        .map(|event| event.data)
        .collect()
}

struct Reply {
    status: u16,
    body: Value,
    raw: String,
}

fn parse_reply(raw: &[u8]) -> Reply {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let head = std::str::from_utf8(&raw[..split]).expect("ASCII HTTP headers");
    let status = head.lines().next().expect("status line")
        .split_whitespace().nth(1).expect("status code").parse::<u16>().expect("numeric status");
    let body: Value = serde_json::from_slice(&raw[split + 4..]).expect("JSON response body");
    Reply { status, body, raw: String::from_utf8_lossy(raw).into_owned() }
}

/// Runs one real TCP request against the runtime. The Host/runtime remain on
/// the test thread; a tiny client thread sends bytes and waits for the reply.
fn send_raw(
    host: &mut Host,
    runtime: &mut OperatorRuntime,
    clock: &ManualClock,
    raw: Vec<u8>,
) -> Reply {
    let addr = runtime.local_addr();
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect to loopback operator endpoint");
        stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(&raw).expect("write complete request");
        stream.flush().unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).expect("read complete response");
        sender.send(bytes).expect("relay response to control thread");
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let raw = loop {
        runtime.poll(host, clock.now());
        match receiver.try_recv() {
            Ok(raw) => break raw,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("operator client disconnected without a response"),
        }
        assert!(Instant::now() < deadline, "operator request was not answered by the Host control thread");
        thread::sleep(Duration::from_millis(2));
    };
    client.join().expect("operator client thread");
    parse_reply(&raw)
}

fn request_bytes(
    method: &str,
    path: &str,
    host: &str,
    token: Option<&str>,
    operator_header: Option<&str>,
    origin: Option<&str>,
    body: Vec<u8>,
) -> Vec<u8> {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(token) = token { text.push_str(&format!("Authorization: Bearer {token}\r\n")); }
    if let Some(marker) = operator_header { text.push_str(&format!("X-HRT-Operator: {marker}\r\n")); }
    if let Some(origin) = origin { text.push_str(&format!("Origin: {origin}\r\n")); }
    text.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()));
    let mut bytes = text.into_bytes();
    bytes.extend_from_slice(&body);
    bytes
}

fn authorized(addr: SocketAddr, token: &str, command: &Value) -> Vec<u8> {
    request_bytes(
        "POST", OPERATOR_PATH, &format!("127.0.0.1:{}", addr.port()),
        Some(token), Some("1"), None, serde_json::to_vec(command).unwrap(),
    )
}

#[test]
fn operator_resolve_released_reselects_only_explicitly_and_consumed_keeps_deduplication() {
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("resolve-lifecycle");
    let original = world.host.any_task_stats(task);
    assert_eq!((original.consumed, original.quarantined, original.held), (0, 1, 0));
    let queued = world.host.any_task_quarantined(task);
    assert_eq!(queued.len(), 1);
    let member = queued[0];
    assert_eq!(member.reason, QuarantineReason::Uncertain);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1);
    assert_eq!(world.device.acts().len(), 1);

    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).expect("explicit operator runtime");
    let addr = runtime.local_addr();
    assert!(addr.ip().is_loopback() && addr.port() != 0, "ephemeral loopback listener: {addr}");
    assert_eq!(runtime.actor(), "operator-a");
    assert_eq!(runtime.endpoint(), format!("http://{addr}{OPERATOR_PATH}"));

    let stats = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"stats","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(stats.status, 200, "{}", stats.raw);
    assert_eq!(stats.body["ok"], json!(true));
    assert_eq!(stats.body["operation"], json!("stats"));
    assert_eq!(stats.body["task_scope"], json!(task.scope));
    assert_eq!(stats.body["task_id"], json!(task.id));
    assert_eq!(stats.body["stats"]["consumed"], json!(0));
    assert_eq!(stats.body["stats"]["quarantined"], json!(1));
    assert_eq!(stats.body["stats"]["held"], json!(0));
    assert_eq!(stats.body["stats"]["last_active_us"], json!(original.last_active_us));

    let list = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"list"})));
    assert_eq!(list.status, 200, "{}", list.raw);
    assert_eq!(list.body["ok"], json!(true));
    assert_eq!(list.body["operation"], json!("list"));
    assert_eq!(list.body["count"], json!(1));
    let entry = &list.body["entries"][0];
    assert_eq!(entry["task_scope"], json!(task.scope));
    assert_eq!(entry["task_id"], json!(task.id));
    assert_eq!(entry["member_namespace"], json!(member.id.namespace));
    assert_eq!(entry["member_object"], json!(member.id.object));
    assert_eq!(entry["member_generation"], json!(member.id.generation));
    assert_eq!(entry["quarantine_reason"], json!("uncertain"));
    assert_eq!(entry["since_us"], json!(member.since_us));
    let accesses = events(&world.host, "operator.access");
    assert_eq!(accesses.len(), 2, "authorized reads are audited on the existing bus");
    assert_eq!(accesses[0]["actor"], json!("operator-a"));
    assert_eq!(accesses[0]["operation"], json!("stats"));
    assert_eq!(accesses[1]["operation"], json!("list"));

    let confirm = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"confirm","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(confirm.status, 409, "{}", confirm.raw);
    assert_eq!(confirm.body["ok"], json!(false));
    assert_eq!(confirm.body["operation"], json!("confirm"));
    assert_eq!(confirm.body["error"], json!("Quarantined"));
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 1, 0));
    assert!(events(&world.host, "tool.task_confirmed").is_empty());
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["actor"], json!("operator-a"));
    assert_eq!(refusals[0]["reason"], json!("Quarantined"));
    assert_eq!(refusals[0]["authenticated"], json!(true));
    assert_eq!(world.device.acts().len(), 1, "the refused confirmation did not act or replay");

    let resolve = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({
        "op":"resolve","task_scope":task.scope,"task_id":task.id,
        "member_namespace":member.id.namespace,"member_object":member.id.object,
        "member_generation":member.id.generation,"resolution":"released"
    })));
    assert_eq!(resolve.status, 200, "{}", resolve.raw);
    assert_eq!(resolve.body["ok"], json!(true));
    assert_eq!(resolve.body["operation"], json!("resolve"));
    assert_eq!(resolve.body["decision"], json!("QuarantineResolved"));
    assert_eq!(resolve.body["resolution"], json!("released"));
    let resolved_events = events(&world.host, "tool.quarantine_resolved");
    assert_eq!(resolved_events.len(), 1);
    assert_eq!(resolved_events[0]["actor"], json!("operator-a"));
    assert_eq!(resolved_events[0]["quarantine_reason"], json!("uncertain"));
    assert_eq!(resolved_events[0]["resolution"], json!("released"));
    assert_eq!(resolved_events[0]["since_us"], json!(member.since_us));
    assert!(world.host.any_quarantined().is_empty());
    assert_eq!(world.host.any_task_stats(task).quarantined, 0);
    assert_eq!(world.device.acts().len(), 1, "resolution itself never replays or sends an effect");

    // Only the next explicit invocation may select the released member again.
    let task_again = world.send_any("resolve-lifecycle");
    assert_eq!(task_again, task);
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2, "one later explicit invocation produced exactly one new act");
    assert_eq!(acts[1].at, acts[0].at, "the released first member is eligible again");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1, "no automatic retry quarantine");
    let audit_text = world.host.bus().snapshot(0).iter().map(|event| event.data.to_string()).collect::<Vec<_>>().join(" ");
    assert!(!audit_text.contains(TOKEN), "operator token never enters bus events");
    runtime.shutdown(&mut world.host);
    drop(runtime);

    // A Consumed resolution records the effect and keeps deduplication: the
    // next explicit call skips member 1 and selects member 2.
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("consumed-lifecycle");
    let member = world.host.any_task_quarantined(task)[0];
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let resolve = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({
        "op":"resolve","task_scope":task.scope,"task_id":task.id,
        "member_namespace":member.id.namespace,"member_object":member.id.object,
        "member_generation":member.id.generation,"resolution":"consumed"
    })));
    assert_eq!(resolve.status, 200, "{}", resolve.raw);
    assert_eq!(resolve.body["decision"], json!("QuarantineResolved"));
    assert_eq!(resolve.body["resolution"], json!("consumed"));
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(world.host.any_task_stats(task).quarantined, 0);
    assert_eq!(world.device.acts().len(), 1, "consumed resolution never replays");
    // The next explicit invocation deliberately drops the original ids:[1]
    // selector. That selector alone would honestly offer nothing (member 1 is
    // still deduplicated). An unfiltered / any-selector call must skip the
    // consumed first member and choose the still-eligible second member.
    let repeated_task = world.send_any_unfiltered("consumed-lifecycle");
    assert_eq!(repeated_task, task, "the repeated explicit call uses the same TaskKey");
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2, "Consumed kept member 1 deduplicated; the next explicit call selected member 2");
    assert_eq!(acts[1].at.as_ref().unwrap().x, 320.0, "consumed first member stayed deduplicated");
    assert_eq!(world.host.any_task_stats(task).consumed, 2);
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_release_reports_in_flight_then_releases_once_with_existing_event() {
    let mut world = OperatorWorld::new();
    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let call = world.host.signal_tool(
        "any", &turn,
        json!({"task":"held-lifecycle","count":1,"selector":{"ids":[1]}}), now + 1,
    );
    assert!(call.is_some());
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1), "old action held");
    let task = world.task("held-lifecycle");
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 0, 1));
    assert_eq!(world.device.acts().len(), 1);
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();

    let stats = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"stats","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(stats.status, 200, "{}", stats.raw);
    assert_eq!(stats.body["stats"]["held"], json!(1));
    assert_eq!(stats.body["stats"]["consumed"], json!(0));
    let release = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"release","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(release.status, 409, "{}", release.raw);
    assert_eq!(release.body["ok"], json!(false));
    assert_eq!(release.body["operation"], json!("release"));
    assert_eq!(release.body["error"], json!("InFlight"));
    let held = world.host.any_task_stats(task);
    assert_eq!((held.consumed, held.quarantined, held.held), (0, 0, 1), "refused release leaves the live lease untouched");
    assert!(events(&world.host, "tool.task_released").is_empty());
    assert_eq!(world.device.acts().len(), 1, "the refusal did not re-send the click");
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["reason"], json!("InFlight"));
    assert_eq!(refusals[0]["actor"], json!("operator-a"));

    world.device.start_acts();
    assert!(pump_until(&mut world, |world| world.host.rounds().is_empty()), "the held synthetic click completes");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
    assert_eq!(world.host.any_task_stats(task).held, 0);
    assert_eq!(world.device.acts().len(), 1, "the rendered receipt does not replay the click");
    world.host.kernel_mut().fail(turn);

    let release = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"release","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(release.status, 200, "{}", release.raw);
    assert_eq!(release.body["ok"], json!(true));
    assert_eq!(release.body["operation"], json!("release"));
    assert_eq!(release.body["decision"], json!("Released"));
    assert_eq!(release.body["consumed"], json!(1));
    assert_eq!(release.body["quarantined"], json!(0));
    assert_eq!(world.host.any_task_stats(task).consumed, 0);
    let released = events(&world.host, "tool.task_released");
    assert_eq!(released.len(), 1, "successful release emits the existing lifecycle event");
    assert_eq!(released[0]["actor"], json!("operator-a"));
    assert_eq!(released[0]["task_scope"], json!(task.scope));
    assert_eq!(released[0]["task_id"], json!(task.id));
    assert_eq!(released[0]["consumed"], json!(1));
    assert_eq!(released[0]["quarantined"], json!(0));
    let accesses = events(&world.host, "operator.access");
    assert!(accesses.iter().any(|event| event["operation"] == json!("release") && event["decision"] == json!("Released")));
    assert_eq!(world.device.acts().len(), 1, "release never sends or replays an effect");

    // A later explicit invocation is the only thing that acts again. The
    // recording device now answers normally instead of holding new acts.
    world.device.hold_acts(false);
    world.send_any("held-lifecycle");
    let acts = world.device.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[1].at, acts[0].at);
    assert_eq!(events(&world.host, "tool.task_released").len(), 1);
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_rejects_bad_credentials_host_origin_schema_and_unknown_tasks_without_ledger_change() {
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("auth-lifecycle");
    let baseline = world.host.any_task_stats(task);
    let baseline_member = world.host.any_quarantined();
    assert_eq!((baseline.consumed, baseline.quarantined, baseline.held), (0, 1, 0));
    assert_eq!(baseline_member.len(), 1);
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let loopback_host = format!("127.0.0.1:{}", addr.port());
    let unknown_id = task.id.wrapping_add(1);
    let unknown = json!({"op":"stats","task_scope":task.scope,"task_id":unknown_id});
    let known = json!({"op":"stats","task_scope":task.scope,"task_id":task.id});
    let loopback_origin = format!("http://{loopback_host}");
    let bad_json = b"not-json".to_vec();
    let mut oversized = vec![b' '; MAX_OPERATOR_BODY_BYTES + 1];
    oversized[0] = b'{';
    let cases: Vec<(Vec<u8>, u16, &str)> = vec![
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, None, Some("1"), None, serde_json::to_vec(&known).unwrap()), 401, "Unauthorized"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(WRONG_TOKEN), Some("1"), None, serde_json::to_vec(&known).unwrap()), 401, "Unauthorized"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), None, None, serde_json::to_vec(&known).unwrap()), 403, "ForbiddenOperatorHeader"),
        (request_bytes("POST", OPERATOR_PATH, &format!("evil.example:{}", addr.port()), Some(TOKEN), Some("1"), None, serde_json::to_vec(&known).unwrap()), 403, "ForbiddenHost"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), Some(loopback_origin.as_str()), serde_json::to_vec(&known).unwrap()), 403, "OriginNotAllowed"),
        (request_bytes("POST", "/estop", &loopback_host, None, None, None, b"{}".to_vec()), 404, "NotFound"),
        (request_bytes("GET", OPERATOR_PATH, &loopback_host, None, None, None, Vec::new()), 405, "MethodNotAllowed"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, bad_json), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"delete","task_scope":task.scope,"task_id":task.id})).unwrap()), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"stats","task_scope":task.scope,"task_id":task.id,"actor":"forged"})).unwrap()), 400, "InvalidRequest"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&unknown).unwrap()), 404, "UnknownTask"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"confirm","task_scope":task.scope,"task_id":unknown_id})).unwrap()), 409, "NothingToConfirm"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"release","task_scope":task.scope,"task_id":unknown_id})).unwrap()), 409, "NothingToRelease"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, serde_json::to_vec(&json!({"op":"resolve","task_scope":task.scope,"task_id":task.id,"member_namespace":baseline_member[0].1.id.namespace,"member_object":baseline_member[0].1.id.object.wrapping_add(7),"member_generation":baseline_member[0].1.id.generation,"resolution":"released"})).unwrap()), 409, "NotQuarantined"),
        (request_bytes("POST", OPERATOR_PATH, &loopback_host, Some(TOKEN), Some("1"), None, oversized), 413, "BodyTooLarge"),
    ];
    for (index, (raw, expected_status, expected_error)) in cases.into_iter().enumerate() {
        let reply = send_raw(&mut world.host, &mut runtime, &world.clock, raw);
        assert_eq!(reply.status, expected_status, "case {index}: {}", reply.raw);
        assert_eq!(reply.body["ok"], json!(false), "case {index}: {}", reply.raw);
        assert_eq!(reply.body["error"], json!(expected_error), "case {index}: {}", reply.raw);
        let stats = world.host.any_task_stats(task);
        assert_eq!((stats.consumed, stats.quarantined, stats.held), (baseline.consumed, baseline.quarantined, baseline.held), "case {index} changed stats");
        assert_eq!(stats.last_active_us, baseline.last_active_us, "case {index} changed activity");
        assert_eq!(world.host.any_quarantined(), baseline_member, "case {index} changed quarantine");
        assert_eq!(world.device.acts().len(), 1, "case {index} produced or replayed an effect");
        assert!(!world.host.is_estopped(), "case {index} never reused /estop semantics");
    }
    for name in ["tool.task_confirmed", "tool.task_released", "tool.quarantine_resolved"] {
        assert!(events(&world.host, name).is_empty(), "rejections must not emit success {name}");
    }
    let refusals = events(&world.host, "operator.refused");
    assert_eq!(refusals.len(), 14, "every well-framed rejection is audited exactly once; the oversized body is refused before audit");
    assert!(events(&world.host, "operator.access").is_empty(), "no rejected request is an authorized access");
    assert!(refusals.iter().all(|event| event.get("token").is_none() && event.get("authorization").is_none()));
    let audit_text = world.host.bus().snapshot(0).iter().map(|event| event.data.to_string()).collect::<Vec<_>>().join(" ");
    for secret in [TOKEN, WRONG_TOKEN] { assert!(!audit_text.contains(secret), "audit events never contain a token"); }
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_explicit_start_validates_token_file_and_actor() {
    let dir = std::env::temp_dir().join(format!("hrt-operator-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.token");
    std::fs::write(&good, format!("{TOKEN}\n")).unwrap();
    assert_eq!(read_operator_token_file(&good).unwrap(), TOKEN.as_bytes());
    let short = dir.join("short.token");
    std::fs::write(&short, "too-short").unwrap();
    assert!(matches!(read_operator_token_file(&short), Err(OperatorStartError::InvalidToken)));
    let over = dir.join("over.token");
    std::fs::write(&over, "a".repeat(1025)).unwrap();
    assert!(matches!(read_operator_token_file(&over), Err(OperatorStartError::InvalidTokenFile(_))));
    let bad = std::env::temp_dir().join(format!("hrt-operator-missing-{}.token", std::process::id()));
    let _ = std::fs::remove_file(&bad);
    assert!(matches!(read_operator_token_file(&bad), Err(OperatorStartError::InvalidTokenFile(_))));
    let mut world = OperatorWorld::new();
    assert!(matches!(OperatorRuntime::start(&mut world.host, "not a valid actor", TOKEN.as_bytes().to_vec(), 0), Err(OperatorStartError::InvalidActor)));
    assert!(matches!(OperatorRuntime::start(&mut world.host, "operator-a", b"too-short".to_vec(), 0), Err(OperatorStartError::InvalidToken)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn token_file_contract_pins_charset_length_line_endings_regular_file_and_1024_byte_cap() {
    let dir = std::env::temp_dir().join(format!(
        "hrt-operator-token-contract-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let invalid = |name: &str, bytes: &[u8]| {
        let path = write(name, bytes);
        assert!(
            matches!(
                read_operator_token_file(&path),
                Err(OperatorStartError::InvalidToken)
            ),
            "{name} must be rejected as an invalid token, not as an unavailable file"
        );
    };

    // Every allowed character class is accepted, with exact 32-byte and
    // 512-byte token boundaries.
    let min_token = b"AZaz09-_.~+/=AZaz09-_.~+/=AZaz09";
    assert_eq!(min_token.len(), 32);
    let min = write("min.token", min_token);
    assert_eq!(read_operator_token_file(&min).unwrap(), min_token);
    let max_token = [b'a'; 512];
    let max = write("max.token", &max_token);
    assert_eq!(read_operator_token_file(&max).unwrap().len(), 512);
    invalid("short31.token", &[b'a'; 31]);
    invalid("long513.token", &[b'a'; 513]);

    // Only trailing CR/LF bytes are stripped; CRLF and repeated line endings
    // are accepted, while inner whitespace or non-ASCII bytes are rejected.
    let crlf = write("crlf.token", format!("{TOKEN}\r\n").as_bytes());
    assert_eq!(read_operator_token_file(&crlf).unwrap(), TOKEN.as_bytes());
    let with_line_endings = format!("{}{}", "b".repeat(512), "\r\n".repeat(256));
    assert_eq!(with_line_endings.len(), 1024);
    let exact_file_cap = write("cap1024.token", with_line_endings.as_bytes());
    assert_eq!(
        read_operator_token_file(&exact_file_cap).unwrap().len(),
        512,
        "a 1024-byte regular file whose token is valid after trailing CR/LF stripping is accepted"
    );
    invalid("empty-after-strip.token", b"\r\n\n");
    let inner_newline = format!("{}\n{}", "a".repeat(16), "b".repeat(16));
    invalid("inner-newline.token", inner_newline.as_bytes());
    invalid("space.token", format!("{} ", "a".repeat(31)).as_bytes());
    invalid("colon.token", format!("{}:", "a".repeat(31)).as_bytes());
    invalid("non-ascii.token", "é".repeat(16).as_bytes());

    // The path must be a readable regular file; a directory is refused as a
    // file-level error without exposing content.
    assert!(matches!(
        read_operator_token_file(&dir),
        Err(OperatorStartError::InvalidTokenFile(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn synthetic_host_without_explicit_operator_start_has_no_operator_audit_or_control_effect() {
    // Default live hr-host constructions do not call OperatorRuntime::start.
    // This Host shows the same normal AnyMatching quarantine remains intact
    // with no operator capability/route/audit activity until an explicit opt-in.
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("default-off");
    assert_eq!((world.host.any_task_stats(task).consumed, world.host.any_task_stats(task).quarantined, world.host.any_task_stats(task).held), (0, 1, 0));
    assert_eq!(world.host.any_quarantined().len(), 1);
    assert_eq!(events(&world.host, "tool.quarantined").len(), 1);
    assert!(events(&world.host, "operator.access").is_empty());
    assert!(events(&world.host, "operator.refused").is_empty());
    assert_eq!(world.device.acts().len(), 1);
}

#[test]
fn hr_host_binary_rejects_partial_operator_opt_in_before_startup() {
    for arguments in [
        vec!["--operator-port", "0"],
        vec!["--operator-token-file", "unused.token"],
        vec!["--operator-actor", "operator-a"],
        vec!["--operator-harness", "--self-test"],
        vec!["--operator-port", "0", "--operator-token-file", "unused.token", "--operator-actor", "operator-a", "--operator-harness"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .args(arguments)
            .output()
            .expect("spawn real hr-host for option validation");
        assert_eq!(output.status.code(), Some(2), "partial opt-in is a typed config error");
        assert!(output.stdout.is_empty(), "no run or endpoint is announced for a refused opt-in");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("operator config error"), "{stderr}");
        assert!(!stderr.contains(TOKEN), "option error never contains the secret");
    }
}

#[test]
fn operator_slow_drip_request_line_obeys_one_absolute_three_second_deadline() {
    let mut world = OperatorWorld::new();
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("slow client connects");
    stream.set_nodelay(true).unwrap();
    let started = Instant::now();
    // One request-line byte every 400ms. The old per-syscall timeout allowed
    // each new byte to restart the wait (up to 2048 bytes). The absolute
    // deadline expires at 3s even though bytes keep arriving before each
    // individual syscall timeout.
    for byte in b"POST /o" {
        stream.write_all(&[*byte]).expect("drip one byte before the deadline");
        thread::sleep(Duration::from_millis(400));
    }
    stream.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("server closes slow request with a bounded response");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(2500), "deadline is not prematurely shortened: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "receiving more bytes must not extend the 3s absolute deadline: {elapsed:?}");
    let reply = parse_reply(&raw);
    assert_eq!(reply.status, 408, "{}", reply.raw);
    assert_eq!(reply.body, json!({"ok": false, "error": "RequestTimeout"}));
    assert!(events(&world.host, "operator.refused").is_empty(), "incomplete framing never reaches Host audit");
    runtime.shutdown(&mut world.host);
    drop(stream);
}

#[test]
fn operator_slow_drip_body_obeys_the_same_absolute_three_second_deadline() {
    let mut world = OperatorWorld::new();
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("body-slow client connects");
    stream.set_nodelay(true).unwrap();
    let headers = format!("POST {OPERATOR_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nContent-Length: 13\r\nConnection: close\r\n\r\n", addr.port());
    stream.write_all(headers.as_bytes()).expect("send complete valid request headers");
    let started = Instant::now();
    // Valid framing names a 13-byte JSON body, but only seven bytes arrive in
    // small pieces. The old single read_exact timeout could be kept alive by
    // each piece; the shared absolute deadline ends the whole read at 3s.
    for byte in b"{\"op\":\"" {
        stream.write_all(&[*byte]).expect("drip one body byte before the deadline");
        thread::sleep(Duration::from_millis(400));
    }
    stream.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("server closes slow body with bounded timeout response");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(2500), "body deadline is not prematurely shortened: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "more body bytes must not extend the shared 3s absolute deadline: {elapsed:?}");
    let reply = parse_reply(&raw);
    assert_eq!(reply.status, 408, "{}", reply.raw);
    assert_eq!(reply.body, json!({"ok": false, "error": "RequestTimeout"}));
    assert!(events(&world.host, "operator.refused").is_empty(), "incomplete body never reaches Host audit");
    assert!(events(&world.host, "operator.access").is_empty());
    runtime.shutdown(&mut world.host);
    drop(stream);
}

#[test]
fn operator_sixteen_slow_connections_are_capped_with_503_then_release_after_deadline() {
    let mut world = OperatorWorld::new();
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let mut slow = Vec::new();
    for _ in 0..16 {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("slow slot connects");
        stream.set_nodelay(true).unwrap();
        stream.write_all(b"P").expect("partial request line starts the worker");
        slow.push(stream);
    }
    thread::sleep(Duration::from_millis(100));
    // The accept queue is ordered: after 16 accepted partial requests the 17th
    // well-formed authorized request receives the worker-direct busy refusal.
    let busy = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"list"})));
    assert_eq!(busy.status, 503, "{}", busy.raw);
    assert_eq!(busy.body, json!({"ok": false, "error": "OperatorBusy"}), "busy JSON is worker-direct and has no operation field");
    assert!(events(&world.host, "operator.refused").is_empty(), "worker capacity refusal is not a Host-handled refusal");
    assert!(events(&world.host, "operator.access").is_empty(), "the busy request was not handled");
    // Each slow worker still shares its one absolute 3s read deadline. After
    // that deadline all 16 slots drain even though clients never send more.
    let deadline = Instant::now() + Duration::from_secs(5);
    let recovered = loop {
        let reply = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"list"})));
        if reply.status != 503 { break reply; }
        assert!(Instant::now() < deadline, "slow connections held the operator slots past the absolute read deadline");
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(recovered.status, 200, "{}", recovered.raw);
    assert_eq!(recovered.body["operation"], json!("list"));
    assert_eq!(events(&world.host, "operator.access").len(), 1, "only the accepted request was handled and audited");
    assert!(events(&world.host, "operator.refused").is_empty());
    runtime.shutdown(&mut world.host);
    drop(slow);
}

#[test]
fn operator_reply_timeout_cancels_pending_request_before_late_host_poll_changes_anything() {
    let mut world = OperatorWorld::new();
    world.device.script([ActScript::uncertain("synthetic lost receipt")]);
    let task = world.send_any("cancel-after-timeout");
    let baseline = world.host.any_task_stats(task);
    let baseline_quarantine = world.host.any_quarantined();
    assert_eq!((baseline.consumed, baseline.quarantined, baseline.held), (0, 1, 0));
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let raw = authorized(addr, TOKEN, &json!({"op":"release","task_scope":task.scope,"task_id":task.id}));
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("client connects for cancellation test");
        stream.set_read_timeout(Some(Duration::from_secs(9))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(&raw).expect("send releasable request");
        stream.flush().unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).expect("worker sends timeout refusal");
        sender.send(bytes).expect("relay timeout response");
    });
    // Deliberately do not call runtime.poll while the worker waits its 5s reply
    // budget. The valid release would clear the quarantine if Host ran it.
    let raw_reply = receiver.recv_timeout(Duration::from_secs(9)).expect("worker reply timeout is bounded");
    client.join().expect("timeout client thread");
    let reply = parse_reply(&raw_reply);
    assert_eq!(reply.status, 503, "{}", reply.raw);
    assert_eq!(reply.body, json!({"ok": false, "error": "OperatorUnavailable"}));
    // A stale pending item may still be in the queue. The later Host poll must
    // observe the canceled state and skip it entirely: no 200, no ledger edit,
    // no tool.task_released, no operator.access/operator.refused.
    assert_eq!(runtime.poll(&mut world.host, world.clock.now()), 0, "canceled pending request is not handled");
    let after = world.host.any_task_stats(task);
    assert_eq!((after.consumed, after.quarantined, after.held), (baseline.consumed, baseline.quarantined, baseline.held));
    assert_eq!(after.last_active_us, baseline.last_active_us);
    assert_eq!(world.host.any_quarantined(), baseline_quarantine, "the later poll did not release quarantine");
    assert_eq!(world.device.acts().len(), 1, "no replay or additional device act");
    assert!(events(&world.host, "tool.task_released").is_empty());
    assert!(events(&world.host, "operator.access").is_empty());
    assert!(events(&world.host, "operator.refused").is_empty(), "the worker timeout is not a Host-refused operation");
    let stats = send_raw(&mut world.host, &mut runtime, &world.clock, authorized(addr, TOKEN, &json!({"op":"stats","task_scope":task.scope,"task_id":task.id})));
    assert_eq!(stats.status, 200, "the runtime remains usable after skipping the canceled item: {}", stats.raw);
    assert_eq!(stats.body["stats"]["quarantined"], json!(1));
    assert_eq!(events(&world.host, "operator.access").len(), 1);
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_accepts_thirty_two_headers_and_refuses_the_next_or_an_oversized_set() {
    let mut world = OperatorWorld::new();
    let mut runtime =
        OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0)
            .unwrap();
    let addr = runtime.local_addr();
    let host = format!("127.0.0.1:{}", addr.port());
    let request = |extra: usize, pad: usize, body: &[u8]| -> Vec<u8> {
        let mut text = format!(
            "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for index in 0..extra {
            text.push_str(&format!("X-Pad-{index}: {}\r\n", "a".repeat(pad)));
        }
        text.push_str("\r\n");
        let mut raw = text.into_bytes();
        raw.extend_from_slice(body);
        raw
    };
    // Six fixed headers plus 26 extra form the documented limit of 32.
    let accepted = send_raw(
        &mut world.host,
        &mut runtime,
        &world.clock,
        request(26, 0, br#"{"op":"list"}"#),
    );
    assert_eq!(accepted.status, 200, "{}", accepted.raw);
    assert_eq!(
        accepted.body,
        json!({"ok": true, "operation": "list", "count": 0, "entries": []})
    );
    assert_eq!(events(&world.host, "operator.access").len(), 1);
    // The 33rd header is refused by the worker before the Host handles it.
    let refused = send_raw(
        &mut world.host,
        &mut runtime,
        &world.clock,
        request(27, 0, b""),
    );
    assert_eq!(refused.status, 400, "{}", refused.raw);
    assert_eq!(
        refused.body,
        json!({"ok": false, "error": "HeadersTooLarge"})
    );
    assert!(refused.body.get("operation").is_none());
    // Three modest headers stay under the per-line bound while their combined
    // bytes exceed the 4096-byte aggregate header budget.
    let oversized = send_raw(
        &mut world.host,
        &mut runtime,
        &world.clock,
        request(3, 1400, b""),
    );
    assert_eq!(oversized.status, 400, "{}", oversized.raw);
    assert_eq!(
        oversized.body,
        json!({"ok": false, "error": "HeadersTooLarge"})
    );
    // A single header line above the per-line bound is refused the same way.
    let long_line = send_raw(
        &mut world.host,
        &mut runtime,
        &world.clock,
        request(1, 4200, b""),
    );
    assert_eq!(long_line.status, 400, "{}", long_line.raw);
    assert_eq!(
        long_line.body,
        json!({"ok": false, "error": "HeadersTooLarge"})
    );
    // The request line has its own 2048-byte bound and 414 response.
    let long_target = format!("{}?{}", OPERATOR_PATH, "a".repeat(2100));
    let long_line_request = format!(
        "POST {long_target} HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let long_request_line = send_raw(
        &mut world.host,
        &mut runtime,
        &world.clock,
        long_line_request.into_bytes(),
    );
    assert_eq!(long_request_line.status, 414, "{}", long_request_line.raw);
    assert_eq!(
        long_request_line.body,
        json!({"ok": false, "error": "RequestLineTooLong"})
    );
    assert_eq!(events(&world.host, "operator.access").len(), 1);
    assert!(events(&world.host, "operator.refused").is_empty());
    runtime.shutdown(&mut world.host);
}

#[test]
fn operator_framing_refusal_precedes_method_routing_and_worker_json_has_no_operation() {
    let mut world = OperatorWorld::new();
    let mut runtime = OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0).unwrap();
    let addr = runtime.local_addr();
    let host = format!("127.0.0.1:{}", addr.port());
    let requests = [
        format!("GET {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nConnection: close\r\n\r\n"),
        format!("OPTIONS {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        format!("POST /estop HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nConnection: close\r\n\r\n"),
    ];
    for raw in requests {
        let reply = send_raw(&mut world.host, &mut runtime, &world.clock, raw.into_bytes());
        assert_eq!(reply.status, 400, "{}", reply.raw);
        assert_eq!(reply.body, json!({"ok": false, "error": "InvalidContentLength"}));
        assert!(reply.body.get("operation").is_none(), "worker-direct refusal has no control-thread operation field");
    }
    assert!(events(&world.host, "operator.refused").is_empty(), "missing framing is refused before the Host thread and is not audited");
    assert!(events(&world.host, "operator.access").is_empty());
    assert!(!world.host.is_estopped(), "POST /estop without framing cannot stop anything");
    assert!(world.device.acts().is_empty());
    runtime.shutdown(&mut world.host);
}

fn harness_config(dir: &std::path::Path) -> String {
    std::fs::create_dir_all(dir.join("browser")).unwrap();
    std::fs::write(dir.join("page.html"), "<html><body>operator harness</body></html>").unwrap();
    std::fs::write(dir.join("browser/adapter.mjs"), "// operator-harness selects the in-process RecordingDevice; this adapter is not launched\n").unwrap();
    let model = dir.join("model.json");
    std::fs::write(&model, r#"{"scripts":[[{"type":"completed"}]]}"#).unwrap();
    let model = model.to_string_lossy().replace('\\', "/");
    let archive = dir.join("archive.sqlite").to_string_lossy().replace('\\', "/");
    let checkpoint = dir.join("state.json").to_string_lossy().replace('\\', "/");
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 12},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": model},
        "archive": {"mode": "durable", "path": archive},
        "checkpoint": {"mode": "durable", "path": checkpoint, "fsync": "FULL"},
        "recovery": {"on_restart": "pause"},
        "triggers": [{
            "slot": 0, "ring": "system", "owner": "host", "clearance": 2,
            "content_classes": ["security", "privacy"],
            "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
            "root_grants": [
                {"holder": "self", "target": "self", "right": "read"},
                {"holder": "self", "target": "self", "right": "new"},
                {"holder": "self", "target": "self", "right": "renew"}
            ],
            "source": {"kind": "external", "external": {"channel": "operator-harness"}},
            "limits": {"max_fires": 20, "expires_at_us": 99_000_000_000_000u64},
            "target": {"kind": "llm"}, "inference": {"protocol": "functions"},
            "input": {"blocks": [{"kind": "text", "text": "operator harness"}]},
            "lifecycle": {"renew_mode": "auto"}
        }]
    }).to_string()
}

#[test]
fn hr_host_binary_operator_harness_serves_authorized_round_and_closes_without_leaking_token() {
    let dir = std::env::temp_dir().join(format!(
        "hrt-operator-harness-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("host.json");
    std::fs::write(&config_path, harness_config(&dir)).unwrap();
    let token_path = dir.join("operator.token");
    std::fs::write(&token_path, format!("{TOKEN}\n")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .arg("--config").arg(&config_path)
        .args(["--operator-port", "0", "--operator-token-file"]).arg(&token_path)
        .args(["--operator-actor", "harness-operator", "--operator-harness", "--self-test"])
        .env("HRT_SELF_TEST_SECONDS", "3")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().expect("spawn real hr-host with its explicitly requested recorded-device harness");
    let stdout = child.stdout.take().unwrap();
    let (stdout_sender, stdout_receiver) = mpsc::channel::<String>();
    let stdout_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => { let _ = stdout_sender.send(line.clone()); }
                Err(error) => { let _ = stdout_sender.send(format!("HARNESS_STDOUT_ERROR: {error}\n")); break; }
            }
        }
    });
    let stderr = child.stderr.take().unwrap();
    let stderr_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut text = String::new();
        let _ = reader.read_to_string(&mut text);
        text
    });
    let mut stdout_text = String::new();
    let mut endpoint = None;
    let announce_deadline = Instant::now() + Duration::from_secs(15);
    while endpoint.is_none() {
        let remaining = announce_deadline.saturating_duration_since(Instant::now());
        let line = stdout_receiver.recv_timeout(remaining).expect("real hr-host announces run and operator endpoint");
        stdout_text.push_str(&line);
        if let Some(rest) = line.trim_end_matches(['\r', '\n']).strip_prefix("hr-host: operator ") {
            endpoint = Some(rest.to_owned());
        }
    }
    let endpoint = endpoint.unwrap();
    assert!(stdout_text.contains("hr-host: run "), "run is announced before endpoint: {stdout_text}");
    assert!(!stdout_text.contains(TOKEN), "stdout never contains the operator secret");
    assert!(endpoint.starts_with("http://127.0.0.1:"), "endpoint is loopback only: {endpoint}");
    let rest = endpoint.strip_prefix("http://").expect("http endpoint");
    let (authority, route) = rest.split_once('/').expect("endpoint route");
    assert_eq!(format!("/{route}"), OPERATOR_PATH);
    let addr: SocketAddr = authority.parse().expect("actual loopback port in endpoint");
    assert_eq!(addr.ip(), std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect announced endpoint");
    stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    stream.write_all(&authorized(addr, TOKEN, &json!({"op":"list"}))).expect("send authorized list to live hr-host");
    stream.flush().unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("live loop returns a bounded operator response");
    let reply = parse_reply(&raw);
    assert_eq!(reply.status, 200, "{}", reply.raw);
    assert_eq!(reply.body, json!({"ok": true, "operation": "list", "count": 0, "entries": []}));
    loop {
        match stdout_receiver.recv_timeout(Duration::from_secs(10)) {
            Ok(line) => stdout_text.push_str(&line),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("harness process did not finish after self-test window: {stdout_text}"),
        }
    }
    stdout_reader.join().expect("stdout reader thread");
    let status = child.wait().expect("wait for harness process");
    let stderr_text = stderr_reader.join().expect("stderr reader thread");
    assert!(status.success(), "harness exit {status:?}\nstdout: {stdout_text}\nstderr: {stderr_text}");
    let summary: Value = stdout_text.lines().rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .expect("final live run summary JSON");
    assert_eq!(summary["operator"], json!(endpoint), "live summary reports only the non-secret endpoint");
    assert!(!stdout_text.contains(TOKEN), "stdout plus summary never contain the token");
    assert!(!stderr_text.contains(TOKEN), "stderr never contains the token");
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_err(), "shutdown closed the operator listener before process exit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hr_host_binary_rejects_duplicate_mixed_and_bad_token_operator_opt_in() {
    let dir = std::env::temp_dir().join(format!(
        "hrt-operator-refusal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let missing_config = dir.join("missing-host.json").to_string_lossy().into_owned();
    let missing_token = dir.join("missing.token").to_string_lossy().into_owned();
    let missing_journal = dir
        .join("missing-journal.jsonl")
        .to_string_lossy()
        .into_owned();
    let parse_cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec!["--operator-port", "0", "--operator-port", "1"],
            "--operator-port may be given only once",
        ),
        (
            vec![
                "--operator-token-file",
                "a.token",
                "--operator-token-file",
                "b.token",
            ],
            "--operator-token-file may be given only once",
        ),
        (
            vec!["--operator-actor", "first", "--operator-actor", "second"],
            "--operator-actor may be given only once",
        ),
        (
            vec!["--config", missing_config.as_str(), "--operator-port"],
            "--operator-port needs a port",
        ),
        (
            vec!["--operator-token-file"],
            "--operator-token-file needs a path",
        ),
        (
            vec!["--operator-actor"],
            "--operator-actor needs an actor label",
        ),
        (
            vec!["--operator-port", "65536"],
            "`65536` is not an operator port",
        ),
        (
            vec!["--operator-port", "http"],
            "`http` is not an operator port",
        ),
    ];
    for (arguments, expected) in parse_cases {
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .args(&arguments)
            .output()
            .expect("spawn real hr-host for operator argument validation");
        assert_eq!(
            output.status.code(),
            Some(2),
            "malformed operator options are a typed config error: {arguments:?}"
        );
        assert!(
            output.stdout.is_empty(),
            "argument refusal announces no run/endpoint: {arguments:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.lines().next(),
            Some(format!("hr-host: {expected}").as_str()),
            "expected typed parse error for {arguments:?}: {stderr}"
        );
        assert!(
            stderr.contains("usage: hr-host --config <path>"),
            "parse refusal prints usage: {stderr}"
        );
    }
    for mode in ["--recovery-check", "--recovery-resume"] {
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .arg("--config")
            .arg(&missing_config)
            .args(["--operator-port", "0", "--operator-token-file"])
            .arg(&missing_token)
            .args(["--operator-actor", "operator-a", mode])
            .output()
            .expect("spawn real hr-host for operator mode mixing");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{mode} mixed with operator options is a typed config error"
        );
        assert!(
            output.stdout.is_empty(),
            "mode mixing announces no run/endpoint"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.trim_end(),
            "hr-host: operator config error: the live operator endpoint cannot be combined with recovery-check or recovery-resume",
            "{mode} must be refused before reading config/token: {stderr}"
        );
        assert!(
            !stderr.contains(&missing_token),
            "mode error never echoes the token path"
        );
    }
    let read_only_cases = [
        (
            "--audit-journal-read",
            "hr-host: audit-journal-read error ",
            "--audit-journal-read is read-only and cannot be combined with Host/config/recovery/self-test/check options",
        ),
        (
            "--audit-journal-check",
            "hr-host: audit-journal-check error ",
            "--audit-journal-check summary is read-only and cannot be combined with Host/config/recovery/self-test/read pagination/filter options",
        ),
    ];
    for (flag, prefix, message) in read_only_cases {
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .arg("--config")
            .arg(&missing_config)
            .args(["--operator-port", "0", "--operator-token-file"])
            .arg(&missing_token)
            .args(["--operator-actor", "operator-a"])
            .arg(flag)
            .arg(&missing_journal)
            .output()
            .expect("spawn real hr-host for read-only mode mixing");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{flag} mixed with operator options is a typed config error"
        );
        assert!(
            output.stdout.is_empty(),
            "read-only mode mixing announces no run/endpoint"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let trimmed = stderr.trim_end();
        let body = trimmed
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("expected {prefix} for {flag}: {stderr}"));
        let error: Value = serde_json::from_str(body).expect("typed read-only error JSON");
        assert_eq!(
            error,
            json!({
                "read_only": true,
                "valid": false,
                "error": {"code": "invalid_argument", "message": message}
            }),
            "{flag} must be refused before reading config/token/journal"
        );
        assert!(
            !stderr.contains(&missing_journal),
            "read-only refusal never echoes the journal path"
        );
        assert!(
            !stderr.contains(&missing_token),
            "read-only refusal never echoes the token path"
        );
    }
    let config_path = dir.join("host.json");
    std::fs::write(&config_path, harness_config(&dir)).unwrap();
    for (name, content, expected) in [
        (
            "missing.token",
            None,
            "the operator token file cannot be opened",
        ),
        (
            "oversized.token",
            Some("a".repeat(1025)),
            "the operator token must be a regular file no larger than 1024 bytes",
        ),
        (
            "long.token",
            Some("a".repeat(513)),
            "operator token must be a bounded high-entropy printable ASCII secret",
        ),
        (
            "invalid-character.token",
            Some(format!("{TOKEN}!")),
            "operator token must be a bounded high-entropy printable ASCII secret",
        ),
    ] {
        let token_path = dir.join(name);
        if let Some(content) = content {
            std::fs::write(&token_path, content).unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .arg("--config")
            .arg(&config_path)
            .args(["--operator-port", "0", "--operator-token-file"])
            .arg(&token_path)
            .args(["--operator-actor", "harness-operator"])
            .output()
            .expect("spawn real hr-host for operator token validation");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{name} is refused as a typed config error before startup"
        );
        assert!(
            output.stdout.is_empty(),
            "{name} refusal announces no run/endpoint"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.trim_end(),
            format!("hr-host: operator config error: {expected}"),
            "{name} must report only the fixed typed error"
        );
        assert!(
            !stderr.contains(TOKEN),
            "{name} refusal never echoes token contents"
        );
        let token_path_text = token_path.to_string_lossy().into_owned();
        assert!(
            !stderr.contains(&token_path_text),
            "{name} refusal never echoes the token path"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hr_host_binary_operator_startup_refuses_invalid_actor_or_bound_port_before_announcing_run() {
    let dir = std::env::temp_dir().join(format!(
        "hrt-operator-startup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("host.json");
    std::fs::write(&config_path, harness_config(&dir)).unwrap();
    let token_path = dir.join("operator.token");
    std::fs::write(&token_path, format!("{TOKEN}\n")).unwrap();
    let invalid_actor = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .arg("--config")
        .arg(&config_path)
        .args(["--operator-port", "0", "--operator-token-file"])
        .arg(&token_path)
        .args([
            "--operator-actor",
            "not a valid actor",
            "--operator-harness",
            "--self-test",
        ])
        .env("HRT_SELF_TEST_SECONDS", "1")
        .output()
        .expect("spawn real hr-host with an invalid operator actor");
    assert_eq!(
        invalid_actor.status.code(),
        Some(2),
        "an invalid actor is a configuration error before the live loop"
    );
    let stdout = String::from_utf8_lossy(&invalid_actor.stdout);
    assert!(
        !stdout.contains("hr-host: run "),
        "invalid actor fails before announcing the run: {stdout}"
    );
    assert!(
        !stdout.contains("hr-host: operator "),
        "invalid actor announces no operator endpoint: {stdout}"
    );
    assert!(
        !stdout.contains(TOKEN),
        "invalid actor stdout never contains the token"
    );
    let stderr = String::from_utf8_lossy(&invalid_actor.stderr);
    assert_eq!(
        stderr.trim_end(),
        "hr-host: operator startup failed: operator actor is not a bounded ASCII audit token",
        "invalid actor must fail with the fixed startup error"
    );
    assert!(
        !stderr.contains(TOKEN),
        "invalid actor stderr never contains the token"
    );
    let held = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let held_port = held.local_addr().unwrap().port().to_string();
    let bound_port = Command::new(env!("CARGO_BIN_EXE_hr-host"))
        .arg("--config")
        .arg(&config_path)
        .arg("--operator-port")
        .arg(&held_port)
        .arg("--operator-token-file")
        .arg(&token_path)
        .args([
            "--operator-actor",
            "harness-operator",
            "--operator-harness",
            "--self-test",
        ])
        .env("HRT_SELF_TEST_SECONDS", "1")
        .output()
        .expect("spawn real hr-host on an occupied operator port");
    assert_eq!(
        bound_port.status.code(),
        Some(1),
        "a bind failure is a runtime startup error before the live loop"
    );
    let stdout = String::from_utf8_lossy(&bound_port.stdout);
    assert!(
        !stdout.contains("hr-host: run "),
        "bind failure happens before announcing the run: {stdout}"
    );
    assert!(
        !stdout.contains("hr-host: operator "),
        "bind failure announces no operator endpoint: {stdout}"
    );
    assert!(
        !stdout.contains(TOKEN),
        "bind failure stdout never contains the token"
    );
    let stderr = String::from_utf8_lossy(&bound_port.stderr);
    let stderr = stderr.trim_end();
    assert!(
        stderr.starts_with(
            "hr-host: operator startup failed: cannot bind the loopback operator endpoint: "
        ),
        "bind failure must report the fixed startup error: {stderr}"
    );
    assert!(
        !stderr.contains(TOKEN),
        "bind failure stderr never contains the token"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn operator_requires_exactly_one_host_operator_and_authorization_header_and_accepts_localhost() {
    let mut world = OperatorWorld::new();
    let mut runtime =
        OperatorRuntime::start(&mut world.host, "operator-a", TOKEN.as_bytes().to_vec(), 0)
            .unwrap();
    let port = runtime.local_addr().port();
    let host = format!("127.0.0.1:{port}");
    let wrong_port = if port == 1 { 2 } else { port - 1 };
    let wrong_host = format!("127.0.0.1:{wrong_port}");
    let body = r#"{"op":"list"}"#;
    let content_length = body.len();
    let framing = "Connection: close\r\nContent-Type: application/json\r\n";

    let refused_before = events(&world.host, "operator.refused").len();
    let acts_before = world.device.acts().len();
    let raw_cases: Vec<(Vec<u8>, u16, &str)> = vec![
        (
            format!(
                "POST {OPERATOR_PATH} HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
            )
            .into_bytes(),
            400,
            "InvalidHost",
        ),
        (
            format!(
                "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
            )
            .into_bytes(),
            400,
            "InvalidHost",
        ),
        (
            format!(
                "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
            )
            .into_bytes(),
            403,
            "ForbiddenOperatorHeader",
        ),
        (
            format!(
                "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
            )
            .into_bytes(),
            401,
            "Unauthorized",
        ),
        (
            format!(
                "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: {wrong_host}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
            )
            .into_bytes(),
            403,
            "ForbiddenHost",
        ),
    ];
    for (index, (raw, status, error)) in raw_cases.into_iter().enumerate() {
        let reply = send_raw(&mut world.host, &mut runtime, &world.clock, raw);
        assert_eq!(reply.status, status, "case {index}: {}", reply.raw);
        assert_eq!(
            reply.body,
            json!({"ok": false, "error": error, "operation": "unknown"}),
            "case {index}: {}",
            reply.raw
        );
        assert!(
            !reply.raw.contains(TOKEN),
            "case {index}: response leaked the token: {}",
            reply.raw
        );
    }
    assert!(events(&world.host, "operator.access").is_empty());
    assert_eq!(
        events(&world.host, "operator.refused").len(),
        refused_before + 5
    );
    assert_eq!(world.device.acts().len(), acts_before);

    let raw = format!(
        "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: localhost:{port}\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\n{framing}Content-Length: {content_length}\r\n\r\n{body}"
    )
    .into_bytes();
    let reply = send_raw(&mut world.host, &mut runtime, &world.clock, raw);
    assert_eq!(reply.status, 200, "{}", reply.raw);
    assert_eq!(
        reply.body,
        json!({"ok": true, "operation": "list", "count": 0, "entries": []})
    );
    assert!(
        !reply.raw.contains(TOKEN),
        "response leaked the token: {}",
        reply.raw
    );
    let access = events(&world.host, "operator.access");
    assert_eq!(access.len(), 1);
    assert_eq!(access[0]["operation"], json!("list"));
    let audit_text = world
        .host
        .bus()
        .snapshot(0)
        .iter()
        .map(|event| event.data.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !audit_text.contains(TOKEN),
        "access audit leaked the token: {audit_text}"
    );
    runtime.shutdown(&mut world.host);
}
