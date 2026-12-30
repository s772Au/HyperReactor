//! Phase 2 P1: minimal, offline, locally deterministic end-to-end evidence fixture.
//!
//! Every case drives the real `Host` with `ManualClock`, a real `RecordingDevice`, and
//! either a test-driven manual transport (no thread; deterministic host steps) or the
//! existing `ScriptedTransport` only to prove cancellation acknowledgement. Durable
//! cases use the real checkpoint/archive files in an isolated temporary directory.
//! No browser, provider, network socket, secret, or paid API is used. CPU time and
//! peak resident memory are sampled on Windows and Linux in isolated children of this
//! binary (the parent suite is not the measured process): 3 independent child
//! samples, each with an unmeasured warmup phase. Values are process-level
//! descriptive samples, not per-Host attribution or a significance claim.
#![cfg(feature = "sqlite")]

use hyperreactor_kernel::{
    Rights, Ring,
    adapter::ActOp,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind},
        state::Status,
    },
    host::{
        Host, HostDeps, ManualClock,
        config::{ArchiveMode, CheckpointMode, HostConfig},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventKind, ObsEvent},
    security::{Mode, Policy, Rule},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const NOW: u64 = 5_000_000;
const STEP_US: u64 = 1_000;
const ACK_WAIT_MS: u64 = 2_000;
const SEED: u64 = 0x2026_1230_5EED;
const PRICE_INPUT_MICRO_USD_PER_TOKEN: u64 = 1;
const PRICE_OUTPUT_MICRO_USD_PER_TOKEN: u64 = 3;
const MAX_WAIT_STEPS: usize = 4_000;
const ISOLATED_CHILD_ENV: &str = "HRT_PHASE2_ISOLATED_CHILD";
const ISOLATED_ROUNDS_PER_SCENARIO: u64 = 6;
const ISOLATED_WARMUP_ROUNDS_PER_SCENARIO: u64 = 2;
const ISOLATED_SAMPLE_COUNT: usize = 3;
static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hr-phase2-evidence-{}-{}-{}",
        std::process::id(),
        label,
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolated temporary directory removed on every return or panic path.
struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        Self(temp_dir(label))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

/// Deterministic scripted model: fixed task text, offered click tool, protocol Functions.
fn model_trigger(max_fires: u32) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "bench".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "phase2 deterministic task".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".to_owned()];
    config.limits.max_fires = Some(max_fires);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn durable_config(dir: &Path) -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.security.policy = open_policy();
    config.archive.mode = Some(ArchiveMode::Durable);
    config.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    config.checkpoint.mode = CheckpointMode::Durable;
    config.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    config
}

fn fresh_config() -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.security.policy = open_policy();
    config
}

/// A transport the test drives by hand. `stream_into` starts no thread and keeps the
/// sink, so every event is in the host queue before the next `step`; this is the same
/// deterministic pattern as `kernel/tests/host_llm.rs` (`ManualTransport`).
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
}
impl ModelTransport for ManualTransport {
    fn stream_into(&self, _req: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.sinks.lock().unwrap().push(sink);
    }
}
impl ManualTransport {
    fn sink(&self, index: usize) -> EventSink {
        self.sinks.lock().unwrap().get(index).cloned().expect("manual stream started")
    }
    fn streams(&self) -> usize {
        self.sinks.lock().unwrap().len()
    }
}

/// Wraps the existing `ScriptedTransport` only to observe `CancelToken` acknowledgement.
/// `in_flight` counts scripted streams whose acknowledgement has not yet been observed;
/// it is decremented ONLY when `CancelToken::wait_acknowledged` returns `true` within the
/// short `ACK_WAIT_MS` window (2 s, far below `ScriptedTransport`'s 10 s `Step::Block`
/// self-timeout). A timeout increments `ack_timeouts` and leaves `in_flight` non-zero, so
/// a stall self-timeout can never be mistaken for cancellation acknowledgement. No scripted
/// thread logic is reimplemented here.
#[derive(Clone)]
struct ObservedTransport {
    inner: ScriptedTransport,
    in_flight: Arc<AtomicUsize>,
    acked: Arc<AtomicUsize>,
    ack_timeouts: Arc<AtomicUsize>,
}
impl ObservedTransport {
    fn new(scripts: Vec<Vec<Step>>) -> Self {
        Self {
            inner: ScriptedTransport::new(scripts),
            in_flight: Arc::new(AtomicUsize::new(0)),
            acked: Arc::new(AtomicUsize::new(0)),
            ack_timeouts: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn requests(&self) -> usize {
        self.inner.requests().len()
    }
    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }
    fn acked(&self) -> usize {
        self.acked.load(Ordering::SeqCst)
    }
    fn ack_timeouts(&self) -> usize {
        self.ack_timeouts.load(Ordering::SeqCst)
    }
}
impl ModelTransport for ObservedTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        let token = cancel.clone();
        let in_flight = self.in_flight.clone();
        let acked = self.acked.clone();
        let ack_timeouts = self.ack_timeouts.clone();
        in_flight.fetch_add(1, Ordering::SeqCst);
        self.inner.stream_into(req, cancel, sink);
        std::thread::spawn(move || {
            if token.wait_acknowledged(Duration::from_millis(ACK_WAIT_MS)) {
                acked.fetch_add(1, Ordering::SeqCst);
                in_flight.fetch_sub(1, Ordering::SeqCst);
            } else {
                // Do not decrement in_flight on timeout: tests must fail visibly.
                ack_timeouts.fetch_add(1, Ordering::SeqCst);
            }
        });
    }
    fn sends_tools(&self, provider: &str, model: &str) -> Option<bool> {
        self.inner.sends_tools(provider, model)
    }
}

fn fresh_host(device: Arc<RecordingDevice>, transport: ManualTransport) -> Host {
    let mut deps = HostDeps::new(device);
    deps.model = Some(Arc::new(transport));
    deps.output = Arc::new(RecordingOutput::new());
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::new(fresh_config(), deps)
}

fn open_durable(dir: &Path, device: Arc<RecordingDevice>, transport: ManualTransport) -> Host {
    let mut deps = HostDeps::new(device);
    deps.model = Some(Arc::new(transport));
    deps.output = Arc::new(RecordingOutput::new());
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(durable_config(dir), deps).expect("durable host opens")
}

fn events(host: &Host, kind: &EventKind) -> Vec<ObsEvent> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| &event.kind == kind)
        .collect()
}

fn other(name: &str) -> EventKind {
    EventKind::Other(name.to_owned())
}

fn register_model(host: &mut Host, now: u64, max_fires: u32) -> hyperreactor_kernel::Handle {
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(model_trigger(max_fires)),
        now,
    )
    .expect("register deterministic model trigger")
}

/// Pre-fire setup only: the device pump answers the initial scene on its own thread.
/// `now` is deliberately NOT advanced and these iterations are NOT counted: repeated
/// steps at the same fixed virtual instant let the host's same-instant direct poll drain
/// the synthetic device. However many wall-clock polls setup needs (0..MAX_WAIT_STEPS),
/// the virtual anchor of every later measured round stays at this fixed `now`; setup
/// wall waits never enter any reported or compared virtual timestamp.
fn observe_scene(host: &mut Host, now: u64) {
    for _ in 0..MAX_WAIT_STEPS {
        host.step(now);
        if host.scene().observed {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    panic!("host did not observe the recording device scene");
}

/// Deliver one external event and step until the test-driven model stream starts.
/// The stream is created synchronously inside `Host::step`, so the loop is deterministic.
fn start_round(host: &mut Host, transport: &ManualTransport, now: &mut u64, steps: &mut u64) {
    let started = host.deliver(
        Event::ExternalChannel {
            channel: "bench".to_owned(),
        },
        *now,
    );
    assert_eq!(started, 1, "one external delivery starts the Trigger");
    for _ in 0..MAX_WAIT_STEPS {
        host.step(*now);
        *now += STEP_US;
        *steps += 1;
        if transport.streams() > 0 {
            return;
        }
    }
    panic!("the model round did not start a stream");
}

fn settle_steps(host: &mut Host, now: &mut u64, steps: &mut u64, wall_poll: bool) -> bool {
    for _ in 0..MAX_WAIT_STEPS {
        host.step(*now);
        *now += STEP_US;
        *steps += 1;
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            return true;
        }
        if wall_poll {
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    false
}

fn wait_until(
    host: &mut Host,
    now: &mut u64,
    steps: &mut u64,
    label: &str,
    mut done: impl FnMut(&Host) -> bool,
) {
    for _ in 0..MAX_WAIT_STEPS {
        host.step(*now);
        *now += STEP_US;
        *steps += 1;
        if done(host) {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    panic!("timed out waiting for {label}");
}

fn call_event(call_id: &str, name: &str, arguments: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn completed(usage: Option<Value>) -> TransportEvent {
    TransportEvent::Completed { usage }
}

fn text_event(text: &str) -> TransportEvent {
    TransportEvent::TextDelta(text.to_owned())
}

fn tokens_usage(input: u64, output: u64) -> Option<Value> {
    Some(json!({ "input_tokens": input, "output_tokens": output }))
}

/// Fixed-seed deterministic generator. No entropy source and no wall clock reach it.
fn next_seed(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}

fn seeded_point_and_usage(seed: &mut u64) -> (u64, u64, u64, u64) {
    let x = 1 + next_seed(seed) % 50;
    let y = 1 + next_seed(seed) % 40;
    let input = 64 + next_seed(seed) % 128;
    let output = 8 + next_seed(seed) % 64;
    (x, y, input, output)
}

fn committed_tokens(host: &Host) -> (u64, u64) {
    let commits = events(host, &EventKind::RoundCommitted);
    let mut input = 0;
    let mut output = 0;
    for event in &commits {
        input += event.data["input_tokens"].as_u64().unwrap_or(0);
        output += event.data["output_tokens"].as_u64().unwrap_or(0);
    }
    (input, output)
}

fn run_success_action(x: u64, y: u64, input_tokens: u64, output_tokens: u64) -> Value {
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut host = fresh_host(device.clone(), transport.clone());
    let mut now = NOW;
    observe_scene(&mut host, now);
    let handle = register_model(&mut host, now, 1);
    let mut steps = 0u64;
    start_round(&mut host, &transport, &mut now, &mut steps);
    let sink = transport.sink(0);
    assert!(sink.send(call_event(
        "c-success",
        "click",
        &json!({ "x": x, "y": y }).to_string()
    )));
    assert!(sink.send(completed(tokens_usage(input_tokens, output_tokens))));
    assert!(
        settle_steps(&mut host, &mut now, &mut steps, true),
        "the action round settles"
    );
    let acts = device.acts();
    assert_eq!(acts.len(), 1, "one click reaches the recording device");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(
        acts[0].at.map(|point| (point.x, point.y)),
        Some((x as f64, y as f64))
    );
    let commits = events(&host, &EventKind::RoundCommitted);
    assert_eq!(commits.len(), 1, "one committed branch");
    assert_eq!(commits[0].data["input_tokens"], json!(input_tokens));
    assert_eq!(commits[0].data["output_tokens"], json!(output_tokens));
    assert_eq!(commits[0].data["cache_receipt"], json!(false));
    assert_eq!(events(&host, &EventKind::EffectApplied).len(), 1);
    assert_eq!(events(&host, &EventKind::RoundAborted).len(), 0);
    assert_eq!(events(&host, &other("intent.refused")).len(), 0);
    assert_eq!(
        host.kernel().state(handle).unwrap().status(),
        Status::Exhausted
    );
    json!({
        "id": "success_action",
        "classification": "success",
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_hit_tokens": Value::Null,
        "effects_applied": 1,
        "rounds_committed": 1,
        "refusals": 0,
        "click": [x, y]
    })
}

fn run_refused_intent(input_tokens: u64, output_tokens: u64) -> Value {
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut host = fresh_host(device.clone(), transport.clone());
    let mut now = NOW;
    observe_scene(&mut host, now);
    let _ = register_model(&mut host, now, 1);
    let mut steps = 0u64;
    start_round(&mut host, &transport, &mut now, &mut steps);
    let sink = transport.sink(0);
    // Ring 2 refuses every tg command except '+'; 'list' must be refused, not executed.
    assert!(sink.send(call_event("c-refused", "tg", r#"{"cmd":"list"}"#)));
    assert!(sink.send(completed(tokens_usage(input_tokens, output_tokens))));
    assert!(settle_steps(&mut host, &mut now, &mut steps, false));
    let refused = events(&host, &other("intent.refused"));
    assert_eq!(refused.len(), 1, "Ring 2 refusal is classified, not executed");
    assert_eq!(events(&host, &EventKind::RoundCommitted).len(), 1);
    assert_eq!(events(&host, &EventKind::RoundAborted).len(), 0);
    assert!(device.acts().is_empty());
    let (input, output) = committed_tokens(&host);
    assert_eq!((input, output), (input_tokens, output_tokens));
    json!({
        "id": "refused_intent",
        "classification": "refused",
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_hit_tokens": Value::Null,
        "effects_applied": 0,
        "rounds_committed": 1,
        "refusals": 1,
        "refusal_op": refused[0].data["op"],
        "refusal_reason": refused[0].data["reason"]
    })
}

fn run_transport_failure() -> Value {
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut host = fresh_host(device.clone(), transport.clone());
    let mut now = NOW;
    observe_scene(&mut host, now);
    let _ = register_model(&mut host, now, 1);
    let mut steps = 0u64;
    start_round(&mut host, &transport, &mut now, &mut steps);
    let sink = transport.sink(0);
    assert!(sink.send(TransportEvent::Failed {
        error: "phase2 scripted transport failure".to_owned(),
    }));
    assert!(settle_steps(&mut host, &mut now, &mut steps, false));
    let aborts = events(&host, &EventKind::RoundAborted);
    assert_eq!(aborts.len(), 1, "a transport failure aborts the round once");
    let reason = aborts[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        reason.contains("phase2 scripted transport failure"),
        "transport failure reason is preserved: {reason}"
    );
    assert!(events(&host, &EventKind::RoundCommitted).is_empty());
    assert!(events(&host, &EventKind::RoundFinished).is_empty());
    assert!(device.acts().is_empty());
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty());
    json!({
        "id": "transport_failure",
        "classification": "failed",
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_hit_tokens": Value::Null,
        "effects_applied": 0,
        "rounds_committed": 0,
        "refusals": 0,
        "aborted_rounds": 1,
        "abort_reason": reason
    })
}

/// Text-only Functions round driven by synchronous events: no device receipt and no
/// transport thread. Setup observes the scene at the fixed virtual instant `NOW` without
/// advancing `now`, so the measured round always starts at `deliver_at == NOW`; the fixed
/// 1 ms step cadence and every absolute/relative timestamp below are anchored to that
/// constant, independent of how many wall-clock polls setup needed. Repeatable by design.
fn run_deterministic_text_round(input_tokens: u64, output_tokens: u64) -> Value {
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut host = fresh_host(device.clone(), transport.clone());
    let mut now = NOW;
    observe_scene(&mut host, now);
    let _ = register_model(&mut host, now, 1);
    let mut steps = 0u64;
    let deliver_at = now;
    assert_eq!(deliver_at, NOW, "setup must not advance the virtual anchor");
    start_round(&mut host, &transport, &mut now, &mut steps);
    let sink = transport.sink(0);
    assert!(sink.send(text_event("phase2 deterministic reply")));
    assert!(sink.send(completed(tokens_usage(input_tokens, output_tokens))));
    assert!(settle_steps(&mut host, &mut now, &mut steps, false));
    let commits = events(&host, &EventKind::RoundCommitted);
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].data["input_tokens"], json!(input_tokens));
    assert_eq!(commits[0].data["output_tokens"], json!(output_tokens));
    assert!(device.acts().is_empty(), "text-only task dispatches no effect");
    let timelines = events(&host, &other("round.timeline"));
    assert_eq!(timelines.len(), 1, "one round.timeline event");
    let timeline = &timelines[0].data;
    let number = |field: &str| -> u64 {
        timeline[field]
            .as_u64()
            .unwrap_or_else(|| panic!("round.timeline.{field} missing: {timeline}"))
    };
    let sent = number("sent_us");
    let first_token = number("first_token_us");
    let round_end = number("round_end_us");
    let commit_at = commits[0].at_us;
    assert_eq!(
        sent, deliver_at,
        "the measured request is sent at the fixed NOW anchor, independent of setup polling"
    );
    assert!(
        deliver_at <= sent && sent <= first_token && first_token <= round_end && round_end <= commit_at,
        "timestamps are ordered: deliver={deliver_at} sent={sent} token={first_token} end={round_end} commit={commit_at}"
    );
    let virtual_elapsed = now - deliver_at;
    json!({
        "id": "success_text",
        "classification": "success",
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_hit_tokens": Value::Null,
        "effects_applied": 0,
        "rounds_committed": 1,
        "refusals": 0,
        "latency": {
            "anchor_us": deliver_at,
            "steps": steps,
            "virtual_elapsed_us": virtual_elapsed,
            "deliver_to_sent_us": sent.saturating_sub(deliver_at),
            "sent_to_first_token_us": first_token.saturating_sub(sent),
            "sent_to_commit_us": commit_at.saturating_sub(sent),
            "deliver_to_commit_us": commit_at.saturating_sub(deliver_at),
            "sent_us": sent,
            "first_token_us": first_token,
            "round_end_us": round_end,
            "commit_at_us": commit_at,
            "opportunity_us": timeline["opportunity_us"],
            "opportunity_us_note": "absolute virtual trigger-opportunity timestamp (not a duration); equals sent_us here",
            "note": "setup polls the scene at fixed NOW without advancing it; round.timeline commit_start_us/commit_end_us are null without a device effect, so commit time is the RoundCommitted event timestamp"
        }
    })
}

fn dir_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Real checkpoint with an unacknowledged, held device effect; drop; reopen; verify the
/// recovery classification is uncertain, nothing replays, and state matches the saved
/// revision. Mirrors `host_recovery.rs` pending/uncertain semantics on a live round.
fn scenario_recovery() -> Value {
    let dir = TempDir::new("recovery");
    let device1 = Arc::new(RecordingDevice::default());
    device1.hold_acts(true);
    let transport1 = ManualTransport::default();
    let mut host1 = open_durable(dir.path(), device1.clone(), transport1.clone());
    let mut now = NOW;
    observe_scene(&mut host1, now);
    let h1 = host1
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(3)),
            now,
        )
        .expect("register durable model trigger");
    let mut steps = 0u64;
    start_round(&mut host1, &transport1, &mut now, &mut steps);
    let sink = transport1.sink(0);
    assert!(sink.send(call_event("c-held", "click", r#"{"x":12,"y":18}"#)));
    assert!(sink.send(completed(None)));
    wait_until(
        &mut host1,
        &mut now,
        &mut steps,
        "held device effect",
        |host| device1.held_tickets().len() == 1 && host.pending_device_effects() == 1,
    );
    assert!(
        events(&host1, &EventKind::RoundCommitted).is_empty(),
        "no receipt means no commit before the checkpoint"
    );
    let config_before = host1.kernel().config(h1).expect("trigger config").clone();
    let fires_before = host1.kernel().state(h1).expect("trigger state").fires();
    let archive_head_before = host1.archive().head(Some(h1));
    let revision = host1
        .checkpoint_now()
        .expect("explicit checkpoint with a pending device effect");
    assert!(revision >= 1);
    drop(host1);

    let device2 = Arc::new(RecordingDevice::default());
    let transport2 = ManualTransport::default();
    let mut host2 = open_durable(dir.path(), device2.clone(), transport2.clone());
    let report = host2.recovery_report().expect("recovery report").clone();
    assert!(report.recovered);
    assert_eq!(report.revision, revision, "restored revision matches saved revision");
    let uncertain_kinds: Vec<String> = report.uncertain.iter().map(|item| item.kind.clone()).collect();
    assert!(
        uncertain_kinds.iter().any(|kind| kind == "device_effect"),
        "unacknowledged device effect must be classified uncertain: {uncertain_kinds:?}"
    );
    assert!(report.uncertain.iter().all(|item| item.kind == "device_effect" || item.kind == "device_request"), "unexpected uncertain kinds: {uncertain_kinds:?}");
    assert_eq!(report.uncertain.len(), 1, "exactly one pending device effect is uncertain");
    assert_eq!(report.interrupted.len(), 1, "exactly one live model round is interrupted");
    assert_eq!(report.abandoned.len(), 0, "no abandoned program/macro work in this fixture");
    assert_eq!(report.paused_triggers.len(), 1, "the restored Trigger starts paused");
    assert_eq!(events(&host2, &EventKind::RoundCommitted).len(), 0);
    assert_eq!(host2.rounds().len(), 0, "no old Round is restored");
    assert_eq!(host2.llm_rounds().len(), 0, "no old model round is restored");
    assert_eq!(host2.pending_device_effects(), 0, "old effects are never rehydrated");
    assert_eq!(transport2.streams(), 0, "no model request is replayed on restart");
    assert!(device2.acts().is_empty(), "no device effect is replayed on restart");
    let h2 = h1;
    assert!(host2.live_handles().iter().any(|handle| *handle == h2), "restored Handle kernel/slot/generation is stable");
    assert_eq!(host2.kernel().state(h2).expect("restored state").status(), Status::Paused);
    assert_eq!(host2.kernel().state(h2).expect("restored state").fires(), fires_before);
    assert_eq!(*host2.kernel().config(h2).expect("restored config"), config_before);
    assert!(host2.archive().await_writes(Duration::from_secs(2)));
    assert_eq!(host2.archive().head(Some(h2)), archive_head_before, "archive head is unchanged by restart");
    let requests_after_restart = transport2.streams();
    let acts_after_restart = device2.acts().len();

    // Explicit resume is the only path that allows new work; it starts a fresh round,
    // never the interrupted one.
    host2.resume_recovered(h2).expect("explicit resume");
    let mut resumed_steps = 0u64;
    start_round(&mut host2, &transport2, &mut now, &mut resumed_steps);
    let sink2 = transport2.sink(0);
    assert!(sink2.send(text_event("phase2 post-recovery round")));
    assert!(sink2.send(completed(tokens_usage(33, 7))));
    assert!(settle_steps(&mut host2, &mut now, &mut resumed_steps, false));
    let commits2 = events(&host2, &EventKind::RoundCommitted);
    assert_eq!(commits2.len(), 1, "a new explicit round commits after resume");
    assert_eq!(commits2[0].data["input_tokens"], json!(33));
    assert!(host2.archive().await_writes(Duration::from_secs(2)));
    let archive_head_after = host2.archive().head(Some(h2));
    assert!(archive_head_after.is_some(), "resumed round commits an archive node");
    assert_ne!(archive_head_after, archive_head_before);
    assert!(device2.acts().is_empty(), "text-only resumed round dispatches no device effect");
    drop(host2);
    json!({
        "checkpoint_revision_positive": revision >= 1,
        "checkpoint_revision_roundtrip_equal": true,
        "recovered": report.recovered,
        "uncertain_count": report.uncertain.len(),
        "uncertain_kinds": uncertain_kinds,
        "interrupted_count": report.interrupted.len(),
        "abandoned_count": report.abandoned.len(),
        "paused_triggers": report.paused_triggers.len(),
        "restored_status": "paused",
        "restored_fires": fires_before,
        "requests_after_restart": requests_after_restart,
        "device_acts_after_restart": acts_after_restart,
        "rounds_after_restart": 0,
        "llm_rounds_after_restart": 0,
        "pending_device_effects_after_restart": 0,
        "archive_head_before": archive_head_before,
        "archive_head_after_resume": archive_head_after,
        "config_equal_after_restart": true,
        "explicit_resume_new_round_commits": 1
    })
}

/// Durable host stopped via the cross-thread StopHandle while a model stream is open.
/// Verifies no retry/new request, queue and payload ledger cleanup, no checkpoint temp
/// file, and that the checkpoint/archive file lock is released by drop.
fn scenario_cancel_and_durable_cleanup() -> Value {
    let dir = TempDir::new("cancel");
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut host = open_durable(dir.path(), device.clone(), transport.clone());
    let mut now = NOW;
    observe_scene(&mut host, now);
    let h = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(3)),
            now,
        )
        .expect("register durable model trigger");
    let mut steps = 0u64;
    start_round(&mut host, &transport, &mut now, &mut steps);
    let streams_before_stop = transport.streams();
    let sink = transport.sink(0);
    assert!(sink.send(text_event("partial before stop")));
    host.step(now);
    now += STEP_US;
    steps += 1;
    assert_eq!(host.llm_rounds().len(), 1, "round is still open before stop");
    assert_eq!(transport.streams(), 1);
    assert_eq!(events(&host, &EventKind::RoundCommitted).len(), 0);

    host.stop_handle().stop();
    let mut stopped = false;
    for _ in 0..MAX_WAIT_STEPS {
        host.step(now);
        now += STEP_US;
        steps += 1;
        if host.is_estopped() && host.rounds().is_empty() && host.llm_rounds().is_empty() {
            stopped = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(stopped, "the stop latch settles the host and its round");
    let _ = steps;
    assert!(host.is_estopped());
    let estop_reason = host.estop_reason().unwrap_or_default().to_owned();
    assert_eq!(estop_reason, "stop handle");
    let aborted = events(&host, &EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the open round is aborted exactly once, not silently dropped");
    assert_eq!(events(&host, &EventKind::RoundCommitted).len(), 0);
    assert_eq!(transport.streams(), streams_before_stop, "no model retry or new request after stop");
    assert!(device.acts().is_empty(), "no device effect was dispatched for text only");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty());
    assert_eq!(host.pending_device_effects(), 0);
    let reserved_normal = host.normal_model_payload_reserved();
    let reserved_total = host.accepted_payload_reserved();
    assert_eq!(reserved_normal, 0, "accepted payload ledger is released on abort");
    assert_eq!(reserved_total, 0);
    let payload_snapshot = host.payload_budget_snapshot();
    assert!(host.archive().await_writes(Duration::from_secs(2)), "archive writer flushes");
    assert!(!dir.path().join("state.checkpoint.tmp").exists(), "checkpoint temporary file is renamed away");
    let files_before_drop = dir_files(dir.path());
    assert!(files_before_drop.iter().all(|name| !name.ends_with(".tmp")), "no temporary files remain: {files_before_drop:?}");
    drop(host);
    let files_after_drop = dir_files(dir.path());
    assert!(files_after_drop.iter().all(|name| !name.ends_with(".tmp")), "no temporary files remain after drop: {files_after_drop:?}");
    assert!(dir.path().join("state.json").exists(), "committed checkpoint survives");
    // Opening the same durable paths proves the exclusive file lock was released on drop.
    let reopen_device = Arc::new(RecordingDevice::default());
    let reopen_transport = ManualTransport::default();
    let host2 = open_durable(dir.path(), reopen_device, reopen_transport);
    let restored = host2.recovery_report().expect("checkpoint reopens after stop");
    let restored_recovered = restored.recovered;
    let restored_paused = restored.paused_triggers.len();
    assert_eq!(restored_paused, 1, "exactly one paused Trigger is restored after stop");
    assert!(restored_recovered);
    assert!(
        restored
            .paused_triggers
            .iter()
            .any(|item| item.slot == h.slot())
    );
    assert!(host2.live_handles().iter().any(|handle| *handle == h), "restored Handle is stable after stop");
    drop(host2);
    json!({
        "stop_reason": estop_reason,
        "aborted_round_events": aborted.len(),
        "delivered_rounds_before_stop": 1,
        "transport_streams_before_stop": streams_before_stop,
        "transport_streams_after_stop": streams_before_stop,
        "device_acts": 0,
        "rounds_after": 0,
        "llm_rounds_after": 0,
        "pending_device_effects": 0,
        "normal_payload_reserved_bytes": reserved_normal,
        "total_payload_reserved_bytes": reserved_total,
        "payload_budget_snapshot": payload_snapshot,
        "checkpoint_tmp_present": false,
        "files_after_drop": files_after_drop,
        "reopen_after_drop": true,
        "paused_restored_triggers": restored_paused
    })
}

/// Uses existing `ScriptedTransport` with `Step::Block`; the round is stopped through
/// the same `StopHandle`. The wrapper's observer records the REAL return value of
/// `CancelToken::wait_acknowledged` in a short 2 s window (far below the 10 s
/// `Step::Block` stall). Only `true` counts as acknowledgement and decrements `in_flight`;
/// a timeout increments `ack_timeouts` and leaves `in_flight` non-zero so the test fails.
/// The abort reason must be the StopHandle cancellation, not a transport failure or stall.
/// This is thread-completion evidence for the scripted fixture only, not an OS thread
/// count or memory measurement.
fn scenario_scripted_producer_stop_ack() -> Value {
    let transport = ObservedTransport::new(vec![vec![
        Step::Event(text_event("partial scripted stream")),
        Step::Block,
    ]]);
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device);
    deps.model = Some(Arc::new(transport.clone()));
    deps.output = Arc::new(RecordingOutput::new());
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut host = Host::new(fresh_config(), deps);
    let mut now = NOW;
    observe_scene(&mut host, now);
    let _ = register_model(&mut host, now, 3);
    let mut steps = 0u64;
    let deadline = Instant::now() + Duration::from_secs(10);
    let started = host.deliver(
        Event::ExternalChannel {
            channel: "bench".to_owned(),
        },
        now,
    );
    assert_eq!(started, 1);
    let mut stream_started = false;
    while Instant::now() < deadline {
        host.step(now);
        now += STEP_US;
        steps += 1;
        if transport.requests() == 1 && host.llm_rounds().len() == 1 && transport.in_flight() == 1 {
            stream_started = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(stream_started, "scripted stream with a blocked producer is in flight");
    let in_flight_before = transport.in_flight();
    let requests_before_stop = transport.requests();
    assert_eq!(in_flight_before, 1);
    assert_eq!(requests_before_stop, 1);
    host.stop_handle().stop();
    let mut settled = false;
    let settle_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < settle_deadline {
        host.step(now);
        now += STEP_US;
        steps += 1;
        if host.is_estopped() && host.rounds().is_empty() && host.llm_rounds().is_empty() {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(settled, "stop settles the scripted round");
    // Wait for the observer's real boolean result; the deadline is shorter than the
    // scripted stall so a stall self-timeout can never satisfy this loop.
    let ack_deadline = Instant::now() + Duration::from_secs(3);
    while (transport.acked() == 0 || transport.in_flight() != 0) && Instant::now() < ack_deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let acked = transport.acked();
    let ack_timeouts = transport.ack_timeouts();
    let in_flight_after = transport.in_flight();
    assert_eq!(acked, 1, "CancelToken::wait_acknowledged returned true exactly once");
    assert_eq!(ack_timeouts, 0, "the short ack observation window did not time out");
    assert_eq!(in_flight_after, 0, "scripted producer acknowledged within the 2 s window");
    assert_eq!(transport.requests(), 1, "blocked script is cancelled, never retried");
    assert_eq!(events(&host, &EventKind::RoundCommitted).len(), 0);
    let aborts = events(&host, &EventKind::RoundAborted);
    assert_eq!(aborts.len(), 1, "the blocked round is aborted exactly once");
    let abort_reason = aborts[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        abort_reason.contains("stop handle"),
        "abort must come from StopHandle, not a transport failure or stall: {abort_reason}"
    );
    assert!(
        !abort_reason.contains("stalled") && !abort_reason.contains("transport failed"),
        "the 10 s Step::Block self-timeout must not be mistaken for cancellation: {abort_reason}"
    );
    let cancellation_acknowledged =
        acked == 1 && ack_timeouts == 0 && in_flight_after == 0 && abort_reason.contains("stop handle");
    assert!(cancellation_acknowledged, "acknowledgement must be a real observed true");
    let _ = steps;
    json!({
        "transport": "ScriptedTransport(Step::Block) wrapped to observe CancelToken acknowledgement",
        "ack_observer_window_ms": ACK_WAIT_MS,
        "ack_observed_count": acked,
        "ack_observation_timeouts": ack_timeouts,
        "cancellation_acknowledged": cancellation_acknowledged,
        "abort_reason": abort_reason,
        "rounds_started": 1,
        "transport_requests_before_stop": requests_before_stop,
        "transport_requests_after_stop": transport.requests(),
        "scripted_producers_in_flight_before_stop": in_flight_before,
        "scripted_producers_in_flight_after_stop": in_flight_after,
        "rounds_after_stop": host.rounds().len(),
        "llm_rounds_after_stop": host.llm_rounds().len()
    })
}

// ---- isolated child-process CPU / memory sampling ----

#[derive(Clone, Debug, Default)]
struct ProcSample {
    user_us: Option<u64>,
    system_us: Option<u64>,
    rss_bytes: Option<u64>,
    peak_rss_bytes: Option<u64>,
    private_bytes: Option<u64>,
}

/// Process CPU and memory counters following the Windows sampler in bench_gperf.
#[cfg(windows)]
fn proc_sample() -> ProcSample {
    use std::ffi::c_void;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct MemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            handle: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            handle: *mut c_void,
            counters: *mut MemoryCountersEx,
            cb: u32,
        ) -> i32;
    }
    let mut out = ProcSample::default();
    unsafe {
        let handle = GetCurrentProcess();
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
            let micros = |time: &FileTime| ((time.high as u64) << 32 | time.low as u64) / 10;
            out.system_us = Some(micros(&kernel));
            out.user_us = Some(micros(&user));
        }
        let mut counters = MemoryCountersEx {
            cb: 0,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
            private_usage: 0,
        };
        counters.cb = std::mem::size_of::<MemoryCountersEx>() as u32;
        if GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0 {
            out.rss_bytes = Some(counters.working_set_size as u64);
            out.peak_rss_bytes = Some(counters.peak_working_set_size as u64);
            out.private_bytes = Some(counters.private_usage as u64);
        }
    }
    out
}

#[cfg(target_os = "linux")]
#[path = "fixtures/linux_proc.rs"]
mod linux_proc;
#[cfg(target_os = "linux")]
use linux_proc::proc_sample;

#[cfg(not(any(windows, target_os = "linux")))]
fn proc_sample() -> ProcSample {
    ProcSample::default()
}

fn isolated_child_report() -> Value {
    // Warm up the allocator, page cache and host threads before the measured window.
    // Warmup rounds are excluded from the CPU delta but their high-water mark stays
    // in peak working set; the measured batch always uses the same fixed seed.
    let mut warmup_seed = SEED ^ 0xA5A5_5A5A_C3C3_3C3C;
    for _ in 0..ISOLATED_WARMUP_ROUNDS_PER_SCENARIO {
        let (x, y, input, output) = seeded_point_and_usage(&mut warmup_seed);
        let outcome = run_success_action(x, y, input, output);
        assert_eq!(outcome["classification"], "success");
    }
    for _ in 0..ISOLATED_WARMUP_ROUNDS_PER_SCENARIO {
        let (_, _, input, output) = seeded_point_and_usage(&mut warmup_seed);
        let outcome = run_deterministic_text_round(input, output);
        assert_eq!(outcome["classification"], "success");
    }
    let start = proc_sample();
    let mut seed = SEED;
    for _ in 0..ISOLATED_ROUNDS_PER_SCENARIO {
        let (x, y, input, output) = seeded_point_and_usage(&mut seed);
        let outcome = run_success_action(x, y, input, output);
        assert_eq!(outcome["classification"], "success");
    }
    for _ in 0..ISOLATED_ROUNDS_PER_SCENARIO {
        let (_, _, input, output) = seeded_point_and_usage(&mut seed);
        let outcome = run_deterministic_text_round(input, output);
        assert_eq!(outcome["classification"], "success");
    }
    let end = proc_sample();
    child_sample_report(&start, &end)
}

fn child_sample_report(start: &ProcSample, end: &ProcSample) -> Value {
    let delta = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => b.checked_sub(a),
        _ => None,
    };
    let user = delta(start.user_us, end.user_us);
    let system = delta(start.system_us, end.system_us);
    let total = match (user, system) {
        (Some(user), Some(system)) => Some(user.saturating_add(system)),
        _ => None,
    };
    let iterations = ISOLATED_ROUNDS_PER_SCENARIO * 2;
    let rounded_ms = |micros: Option<u64>| micros.map(|us| (us as f64) / 1000.0);
    let measured = total.is_some()
        && end.peak_rss_bytes.is_some_and(|bytes| bytes > 0)
        && end.rss_bytes.is_some_and(|bytes| bytes > 0);
    #[cfg(target_os = "linux")]
    let ticks_per_second = Some(rustix::param::clock_ticks_per_second());
    #[cfg(not(target_os = "linux"))]
    let ticks_per_second: Option<u64> = None;
    json!({
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "sampler": if cfg!(windows) {
            "Windows GetProcessTimes (user/system CPU, 100 ns ticks) and psapi GetProcessMemoryInfo (working set, peak working set, private usage)"
        } else if cfg!(target_os = "linux") {
            "Linux /proc/self/stat utime and stime in clock ticks, /proc/self/status VmRSS and VmHWM in KiB"
        } else {
            "unavailable on this platform"
        },
        "workload": "deterministic success_action + success_text rounds, each creating a fresh Host with RecordingDevice pump and ManualTransport",
        "warmup_iterations": ISOLATED_WARMUP_ROUNDS_PER_SCENARIO * 2,
        "iterations": iterations,
        "measured": measured,
        "cpu_ticks_per_second": ticks_per_second,
        "cpu_user_us": user,
        "cpu_system_us": system,
        "cpu_total_us": total,
        "cpu_user_ms": rounded_ms(user),
        "cpu_system_ms": rounded_ms(system),
        "cpu_total_ms": rounded_ms(total),
        "cpu_total_ms_per_iteration": total
            .map(|us| (us as f64) / 1000.0 / iterations as f64),
        "rss_start_bytes": start.rss_bytes,
        "rss_end_bytes": end.rss_bytes,
        "private_end_bytes": end.private_bytes,
        "peak_rss_bytes": end.peak_rss_bytes,
        "note": "start sample is taken inside the child after test-binary startup and the unmeasured warmup phase, so CPU is the measured workload delta; peak working set includes the child's startup and warmup baseline; the parent test process and harness are excluded"
    })
}

fn run_isolated_child() {
    let report = isolated_child_report();
    let text = serde_json::to_string_pretty(&report).expect("isolated child report serializes");
    println!("PHASE2_E2E_ISOLATED_BEGIN\n{text}\nPHASE2_E2E_ISOLATED_END");
}

fn parse_isolated_child_output(output: &std::process::Output, sample_index: usize) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "isolated phase2 child sample {sample_index} must succeed: status={}, stdout tail:\n{}\nstderr:\n{}",
        output.status,
        &stdout[stdout.len().saturating_sub(2000)..],
        String::from_utf8_lossy(&output.stderr)
    );
    const BEGIN: &str = "PHASE2_E2E_ISOLATED_BEGIN";
    const END: &str = "PHASE2_E2E_ISOLATED_END";
    let start = stdout
        .find(BEGIN)
        .map(|at| at + BEGIN.len())
        .expect("isolated child prints the begin marker");
    let length = stdout[start..]
        .find(END)
        .expect("isolated child prints the end marker");
    let report: Value = serde_json::from_str(stdout[start..start + length].trim())
        .expect("isolated child report is valid JSON");
    assert_eq!(
        report["iterations"],
        json!(ISOLATED_ROUNDS_PER_SCENARIO * 2)
    );
    assert_eq!(
        report["warmup_iterations"],
        json!(ISOLATED_WARMUP_ROUNDS_PER_SCENARIO * 2)
    );
    if cfg!(windows) {
        assert_eq!(
            report["measured"],
            json!(true),
            "Windows sampler must report live counters in sample {sample_index}: {report}"
        );
        assert!(
            report["cpu_total_ms"].as_f64().is_some_and(|ms| ms > 0.0),
            "isolated workload must consume measurable CPU in sample {sample_index}: {report}"
        );
    }
    if report["measured"]
        .as_bool()
        .expect("child measurement status")
    {
        assert!(
            report["peak_rss_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "isolated process must report peak working set in sample {sample_index}: {report}"
        );
        assert!(
            report["rss_end_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0),
            "isolated process must report final working set in sample {sample_index}: {report}"
        );
    }
    report
}

fn metric_summary(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({ "count": 0, "status": "not_measured" });
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let count = sorted.len();
    let median = if count % 2 == 1 {
        sorted[count / 2]
    } else {
        (sorted[count / 2 - 1] + sorted[count / 2]) / 2.0
    };
    let mean = sorted.iter().sum::<f64>() / count as f64;
    let variance = sorted
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / count as f64;
    json!({
        "count": count,
        "min": sorted[0],
        "median": median,
        "max": sorted[count - 1],
        "mean": mean,
        "variance": variance,
        "stddev": variance.sqrt()
    })
}

fn metric_values(samples: &[Value], key: &str) -> Vec<f64> {
    samples
        .iter()
        .filter_map(|sample| sample[key].as_f64())
        .collect()
}

fn measure_isolated_process() -> Value {
    let exe = std::env::current_exe().expect("current phase2 test executable");
    let mut samples = Vec::with_capacity(ISOLATED_SAMPLE_COUNT);
    for sample_index in 0..ISOLATED_SAMPLE_COUNT {
        let output = std::process::Command::new(&exe)
            .args([
                "--exact",
                "phase2_local_e2e_benchmark_contract",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ISOLATED_CHILD_ENV, "1")
            .env_remove("HRT_PHASE2_EVIDENCE_OUT")
            .output()
            .expect("spawn the isolated phase2 child process");
        samples.push(parse_isolated_child_output(&output, sample_index + 1));
    }
    let measured = samples.len() == ISOLATED_SAMPLE_COUNT
        && samples
            .iter()
            .all(|sample| sample["measured"].as_bool() == Some(true));
    let summary = json!({
        "cpu_total_ms": metric_summary(&metric_values(&samples, "cpu_total_ms")),
        "cpu_total_ms_per_iteration": metric_summary(&metric_values(&samples, "cpu_total_ms_per_iteration")),
        "peak_rss_bytes": metric_summary(&metric_values(&samples, "peak_rss_bytes")),
        "rss_end_bytes": metric_summary(&metric_values(&samples, "rss_end_bytes")),
        "private_end_bytes": metric_summary(&metric_values(&samples, "private_end_bytes"))
    });
    let measured_iterations_total = samples.len() as u64 * ISOLATED_ROUNDS_PER_SCENARIO * 2;
    assert_eq!(samples.len(), ISOLATED_SAMPLE_COUNT);
    assert_eq!(
        measured_iterations_total,
        ISOLATED_SAMPLE_COUNT as u64 * ISOLATED_ROUNDS_PER_SCENARIO * 2
    );
    if cfg!(windows) {
        assert!(measured, "all Windows isolated samples must be measured");
    }
    if measured {
        for key in [
            "cpu_total_ms",
            "cpu_total_ms_per_iteration",
            "peak_rss_bytes",
            "rss_end_bytes",
            "private_end_bytes",
        ] {
            let metric = &summary[key];
            if cfg!(target_os = "linux") && key == "private_end_bytes" {
                assert_eq!(metric["count"], 0);
                continue;
            }
            assert_eq!(metric["count"], json!(ISOLATED_SAMPLE_COUNT), "{key} count");
            let min = metric["min"].as_f64().expect("metric min");
            let median = metric["median"].as_f64().expect("metric median");
            let max = metric["max"].as_f64().expect("metric max");
            let stddev = metric["stddev"].as_f64().expect("metric stddev");
            assert!(min <= median && median <= max, "{key} ordering: {metric}");
            assert!(
                stddev.is_finite() && stddev >= 0.0,
                "{key} stddev: {metric}"
            );
        }
    }
    json!({
        "sample_count": samples.len(),
        "warmup_iterations_per_sample": ISOLATED_WARMUP_ROUNDS_PER_SCENARIO * 2,
        "measured_iterations_per_sample": ISOLATED_ROUNDS_PER_SCENARIO * 2,
        "measured_iterations_total": measured_iterations_total,
        "all_samples_measured": measured,
        "summary_definition": "min/median/max/mean/variance/population stddev across independent child invocations; descriptive only, not a significance test",
        "summary": summary,
        "samples": samples
    })
}

fn cpu_memory_summary(isolated: &Value, measured: bool) -> Value {
    let first = isolated["samples"].get(0).cloned().unwrap_or(Value::Null);
    let sampling = json!({
        "sample_count": isolated["sample_count"],
        "warmup_iterations_per_sample": isolated["warmup_iterations_per_sample"],
        "measured_iterations_per_sample": isolated["measured_iterations_per_sample"],
        "measured_iterations_total": isolated["measured_iterations_total"],
        "protocol": "3 sequential invocations of current_exe with --exact phase2_local_e2e_benchmark_contract --nocapture --test-threads=1 and HRT_PHASE2_ISOLATED_CHILD=1. Each child runs 2 warmup success_action + 2 warmup success_text rounds before the start sample, then 6 success_action + 6 success_text rounds between process samples.",
        "summary_definition": isolated["summary_definition"]
    });
    if !measured {
        return json!({
            "status": "unverified",
            "sampling": sampling,
            "summary": isolated["summary"],
            "samples": isolated["samples"],
            "cpu": {
                "status": "not_measured",
                "reason": "one or more children lack complete process counters on this platform"
            },
            "memory": {
                "status": "not_measured",
                "reason": "one or more children lack complete process counters on this platform"
            },
            "isolated_child": first
        });
    }
    json!({
        "status": "measured",
        "scope": "process-isolated child invocations of this test binary; each child runs only warmup and the measured deterministic workload, and the parent test suite is excluded",
        "method": first["sampler"],
        "workload": first["workload"],
        "iterations": first["iterations"],
        "sampling": sampling,
        "summary": isolated["summary"],
        "samples": isolated["samples"],
        "cpu": {
            "status": "measured",
            "user_ms": first["cpu_user_ms"],
            "system_ms": first["cpu_system_ms"],
            "total_ms": first["cpu_total_ms"],
            "total_ms_per_iteration": first["cpu_total_ms_per_iteration"],
            "repeat_variation": isolated["summary"]["cpu_total_ms"],
            "per_iteration_repeat_variation": isolated["summary"]["cpu_total_ms_per_iteration"],
            "note": "user_ms/system_ms/total_ms are the first child sample for continuity; 3-sample min/median/max/mean/variance/stddev are in summary; CPU is a child-process delta sampled after test-binary startup and the unmeasured warmup phase; no per-Host attribution"
        },
        "memory": {
            "status": "measured",
            "rss_start_bytes": first["rss_start_bytes"],
            "rss_end_bytes": first["rss_end_bytes"],
            "peak_rss_bytes": first["peak_rss_bytes"],
            "private_end_bytes": first["private_end_bytes"],
            "peak_rss_repeat_variation": isolated["summary"]["peak_rss_bytes"],
            "note": if cfg!(target_os = "linux") {
                "VmRSS and VmHWM are process-wide estimates. The peak includes startup and warmup. Private commit charge is unavailable and stays null."
            } else {
                "Working set, peak working set and private usage come from GetProcessMemoryInfo and include warmup, startup and fixture allocations."
            }
        },
        "caveats": [
            "includes each child's device pump and archive threads and the test thread inside the measured process",
            "the profile named in environment.profile changes absolute numbers; this is not a performance claim or cross-platform result",
            "3 independent child samples with 4 unmeasured warmup rounds per child; variance/stddev are descriptive population statistics over 3 samples, not a confidence interval or significance test",
            "peak working set includes the warmup phase and the test-binary startup baseline; the CPU delta starts after warmup",
            "each OS and architecture requires a separate run. Linux CPU deltas have clock-tick resolution and can be zero"
        ],
        "isolated_child": first
    })
}

#[test]
fn phase2_local_e2e_benchmark_contract() {
    if std::env::var_os(ISOLATED_CHILD_ENV).is_some() {
        run_isolated_child();
        return;
    }
    let mut seed = SEED;
    let (x, y, success_in, success_out) = seeded_point_and_usage(&mut seed);
    let (_, _, refused_in, refused_out) = seeded_point_and_usage(&mut seed);
    let (_, _, text_in, text_out) = seeded_point_and_usage(&mut seed);

    let success_action = run_success_action(x, y, success_in, success_out);
    let refused = run_refused_intent(refused_in, refused_out);
    let failure = run_transport_failure();
    let latency_runs: Vec<Value> = (0..3)
        .map(|_| run_deterministic_text_round(text_in, text_out))
        .collect();
    assert_eq!(latency_runs[0], latency_runs[1], "fixed-step latency repeat 1 == 2");
    assert_eq!(latency_runs[1], latency_runs[2], "fixed-step latency repeat 2 == 3");
    let text_success = latency_runs[0].clone();
    let latency = text_success["latency"].clone();
    assert!(latency["steps"].as_u64().unwrap_or(0) > 0);
    assert!(latency["virtual_elapsed_us"].as_u64().unwrap_or(0) > 0);

    let recovery = scenario_recovery();
    let cancellation = scenario_cancel_and_durable_cleanup();
    let producer = scenario_scripted_producer_stop_ack();
    let isolated = measure_isolated_process();
    let isolated_measured = isolated["all_samples_measured"].as_bool() == Some(true);

    let tasks = vec![
        success_action.clone(),
        refused.clone(),
        failure.clone(),
        json!({
            "id": "success_text",
            "classification": text_success["classification"],
            "input_tokens": text_success["input_tokens"],
            "output_tokens": text_success["output_tokens"],
            "cache_hit_tokens": text_success["cache_hit_tokens"],
            "effects_applied": text_success["effects_applied"],
            "rounds_committed": text_success["rounds_committed"],
            "refusals": text_success["refusals"]
        }),
    ];
    let count = |class: &str| -> usize {
        tasks
            .iter()
            .filter(|task| task["classification"] == class)
            .count()
    };
    let successes = count("success");
    let refusals = count("refused");
    let failures = count("failed");
    assert_eq!(tasks.len(), 4);
    assert_eq!(successes, 2, "success_action + success_text");
    assert_eq!(refusals, 1, "refused_intent");
    assert_eq!(failures, 1, "transport_failure");
    assert_eq!(successes + refusals + failures, tasks.len());
    let input_total: u64 = tasks
        .iter()
        .map(|task| task["input_tokens"].as_u64().unwrap_or(0))
        .sum();
    let output_total: u64 = tasks
        .iter()
        .map(|task| task["output_tokens"].as_u64().unwrap_or(0))
        .sum();
    let cost_micro_usd = input_total
        .saturating_mul(PRICE_INPUT_MICRO_USD_PER_TOKEN)
        .saturating_add(output_total.saturating_mul(PRICE_OUTPUT_MICRO_USD_PER_TOKEN));
    let input_expected = success_in + refused_in + text_in;
    let output_expected = success_out + refused_out + text_out;
    assert_eq!(input_total, input_expected, "committed input tokens match scripted receipts");
    assert_eq!(output_total, output_expected, "committed output tokens match scripted receipts");

    let summary = json!({
        "schema": "phase2-local-e2e-v1",
        "environment": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "feature_sqlite": cfg!(feature = "sqlite"),
            "clock": "virtual clock: setup polls the synthetic scene at fixed NOW without advancing it; each measured Host::step advances the fixture's now by 1000 us manually (ManualClock itself does not auto-advance); measured timestamps are anchored at NOW; wall-clock sleeps only bound setup/thread/ack waits and never enter reported virtual timestamps",
            "network": "none: no socket/browser/provider path is exercised by this fixture",
            "device": "RecordingDevice (synthetic scene and click receipts)",
            "model": "ManualTransport events driven synchronously by the test (fresh scripted steps)"
        },
        "seed": SEED,
        "tasks": {
            "suite": "fixed deterministic classification suite, not a statistical success rate",
            "total": tasks.len(),
            "success": successes,
            "refused": refusals,
            "failed": failures,
            "success_rate": successes as f64 / tasks.len() as f64,
            "input_tokens": input_total,
            "output_tokens": output_total,
            "outcomes": tasks
        },
        "cost": {
            "currency": "synthetic micro-USD",
            "scope": "fixed task suite; scripted token receipts only, no real provider charge",
            "input_micro_usd_per_token": PRICE_INPUT_MICRO_USD_PER_TOKEN,
            "output_micro_usd_per_token": PRICE_OUTPUT_MICRO_USD_PER_TOKEN,
            "task_suite_micro_usd": cost_micro_usd,
            "note": "illustrative integer unit prices, not a provider tariff"
        },
        "latency": {
            "definition": "text-only Functions round; synchronous test-driven transport; setup at fixed NOW without advancing its clock; measured steps manually advance 1000 us each; all virtual timestamps anchored at NOW",
            "anchor_us": NOW,
            "repeats": latency_runs.len(),
            "all_repeats_equal": true,
            "metrics": latency,
            "excluded": "device receipt/pump scheduling and wall-clock time are not included in this deterministic latency"
        },
        "recovery": recovery,
        "cancellation": cancellation,
        "producer_thread_ack": producer,
        "cpu_memory": cpu_memory_summary(&isolated, isolated_measured),
        "limits": [
            "synthetic RecordingDevice and test-driven model only; no browser, real OS isolation, real provider, network or paid call",
            "fixed 4-task classification suite: failed and refused tasks stay in the denominator",
            "CPU and peak resident memory require Windows or readable Linux procfs. Each of 3 children runs 4 warmup rounds then 12 workload rounds. Process counters include device pump and archive threads. No per-Host attribution or OS thread counts.",
            "scripted producer ack counts only a real wait_acknowledged==true within a 2 s window (< the 10 s Step::Block self-timeout); it is not an OS thread count",
            "wall-clock latencies and throughput are not measured by this test; wall-clock sleeps are bounded waits only and never enter reported virtual timestamps"
        ]
    });

    let text = serde_json::to_string_pretty(&summary).expect("summary serializes");
    println!("PHASE2_E2E_EVIDENCE_BEGIN\n{text}\nPHASE2_E2E_EVIDENCE_END");
    if let Ok(path) = std::env::var("HRT_PHASE2_EVIDENCE_OUT") {
        let path = path.trim();
        if !path.is_empty() {
            let path = PathBuf::from(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create evidence output directory");
            }
            std::fs::write(&path, format!("{text}\n")).expect("write evidence summary JSON");
        }
    }
}
