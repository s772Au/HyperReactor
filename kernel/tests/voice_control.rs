//! P03/G-08 formal host tests: trusted local voice Query, partial merge,
//! Redirect cancellation and deterministic Stop. No real microphone or ASR is
//! used; a test constructs VoiceIndication through the trusted VoiceGate.

use hyperreactor_kernel::{
    Handle, Rights,
    host::{
        Host, HostDeps, ManualClock, VoiceSendError, VoiceSubmission,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventKind, voice::{FinalQueryProgress, final_query_progress}},
    security::{Mode, Policy, Rule},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
    voice::{VoiceAckKind, VoiceGate, truncate_utterance},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const NOW: u64 = 10_000_000;
const FAR: u64 = 9_000_000_000_000_000;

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

fn model_section() -> Value {
    json!({"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"})
}

fn admission(voice_rpm: u32, hard_rpm: u32, voice_slots: u32, concurrency: u32) -> Value {
    json!({
        "base_rpm": hard_rpm.saturating_sub(2).max(1),
        "hard_rpm": hard_rpm,
        "voice_rpm": voice_rpm,
        "concurrency": concurrency,
        "voice_slots": voice_slots
    })
}

fn trigger(channel: &str, budget: Value, rights: &[&str], ring: &str) -> Value {
    json!({
        "ring": ring,
        "rights": rights,
        "source": {"kind": "external", "external": {"channel": channel}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {
            "blocks": [{"kind": "text", "text": format!("static prompt {channel}")}],
            "tools": {"core": true, "tail": ["click"]}
        },
        "schedule": {"max_inflight": 4},
        "limits": {"max_fires": 10000, "expires_at_us": FAR, "budget": budget},
        "lifecycle": {"renew_mode": "auto"}
    })
}

fn voice_trigger(budget: Value, rights: &[&str], ring: &str) -> Value {
    trigger("voice", budget, rights, ring)
}

const ALL_RIGHTS: &[&str] = &["fire", "renew", "commit", "inference", "hid"];
const NO_INFERENCE_RIGHTS: &[&str] = &["fire", "renew", "commit"];
const NORMAL_RIGHTS: &[&str] = &["fire", "renew", "commit"];

fn parse_doc(doc: Value) -> HostConfig {
    HostConfig::from_json_str(&doc.to_string()).expect("the formal document parses")
}

struct Booted {
    host: Host,
    handles: Vec<Handle>,
    transport: Arc<ManualTransport>,
    device: Arc<RecordingDevice>,
}


fn boot_doc(doc: Value) -> Booted {
    let mut config = parse_doc(doc);
    config.security.policy = open_policy();
    let planned = config.resolve(NOW).expect("the configuration resolves").triggers;
    let transport = Arc::new(ManualTransport::default());
    let device = Arc::new(RecordingDevice::default());
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(transport.clone());
    deps.clock = clock;
    deps.output = Arc::new(RecordingOutput::new());
    let mut host = Host::new(config, deps);
    let mut handles = Vec::new();
    for planned in &planned {
        let handle = host
            .register(
                planned.slot,
                planned.ring,
                planned.rights,
                planned.config.clone(),
                NOW,
            )
            .unwrap_or_else(|error| panic!("trigger {}: {error}", planned.id));
        handles.push(handle);
    }
    host.step(NOW);
    // A model round that plans an effect must see the device's initial scene;
    // otherwise the first real scene reply (epoch 1) correctly rejects the
    // epoch-0 planned click. Wait for the public scene observation, not a tick.
    let scene_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !host.scene().observed && std::time::Instant::now() < scene_deadline {
        host.step(NOW);
        if !host.scene().observed { thread::sleep(Duration::from_micros(200)); }
    }
    assert!(host.scene().observed, "the initial scene is observed before the voice turn");
    Booted { host, handles, transport, device }
}

fn doc(voice: Option<Value>, admission: Value, triggers: Vec<Value>) -> Value {
    let mut doc = json!({
        "device": {"url": "page.html"},
        "model": model_section(),
        "kernel": {"slots": 12, "admission": admission},
        "triggers": triggers
    });
    if let Some(voice) = voice {
        doc["voice"] = voice;
    }
    doc
}

fn voice_on() -> Value {
    json!({"enabled": true})
}

type TestPause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

/// A transport the test drives by hand. Every request keeps its sink and its
/// cancellation token so a test can complete or cancel it on its own thread.
#[derive(Clone, Default)]
struct ManualTransport {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    sinks: Arc<Mutex<Vec<EventSink>>>,
    cancels: Arc<Mutex<Vec<CancelToken>>>,
    // One artificial pause to let the trusted producer act during a drain.
    pause: Arc<Mutex<Option<TestPause>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        self.cancels.lock().unwrap().push(cancel);
        self.sinks.lock().unwrap().push(sink);
        if let Some((entered, resume)) = self.pause.lock().unwrap().take() {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}

impl ManualTransport {
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
    fn len(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn send_event(&self, index: usize, event: TransportEvent) {
        let sink = self
            .sinks
            .lock()
            .unwrap()
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("stream {index} did not start"));
        let _ = sink.send(event);
    }
    fn complete(&self, index: usize) {
        self.send_event(index, TransportEvent::Completed { usage: None });
    }
    fn function_call(&self, index: usize, call_id: &str, name: &str, arguments: &str) {
        self.send_event(
            index,
            TransportEvent::FunctionArgsDone {
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            },
        );
    }
    fn is_cancelled(&self, index: usize) -> bool {
        self.cancels
            .lock()
            .unwrap()
            .get(index)
            .is_some_and(|cancel| cancel.is_cancelled())
    }
    fn payload(&self, index: usize) -> Value {
        let requests = self.requests();
        let request = requests.get(index).expect("a request");
        let text = request
            .input
            .last()
            .and_then(|item| item["content"][0]["text"].as_str())
            .expect("a final user input_text item");
        serde_json::from_str(text).expect("the voice payload is JSON data")
    }
}

fn pump_until(host: &mut Host, now: &mut u64, done: impl Fn(&Host) -> bool) {
    for _ in 0..6000 {
        host.step(*now);
        if done(host) {
            return;
        }
        *now += 1_000;
        thread::sleep(Duration::from_micros(200));
    }
    panic!("the host did not reach the state");
}

fn pump_quiet(host: &mut Host, now: &mut u64) {
    for _ in 0..25 {
        host.step(*now);
        *now += 1_000;
        thread::sleep(Duration::from_micros(300));
    }
}

fn events(host: &Host) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    host.bus().snapshot(0)
}

fn count_kind(host: &Host, kind: &EventKind) -> usize {
    events(host).iter().filter(|event| &event.kind == kind).count()
}

fn round_events(host: &Host, kind: EventKind, round: u64) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    events(host)
        .into_iter()
        .filter(|event| event.kind == kind && event.round == Some(round))
        .collect()
}

fn wait_device_estop(device: &RecordingDevice) -> Vec<String> {
    for _ in 0..500 {
        let estops = device.estops();
        if !estops.is_empty() {
            return estops;
        }
        thread::sleep(Duration::from_millis(2));
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Configuration default and disabled negative cases
// ---------------------------------------------------------------------------

#[test]
fn disabled_voice_has_no_events_no_requests_and_stop_does_not_estop() {
    let mut booted = boot_doc(doc(
        None,
        admission(1, 4, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let query = booted.host.voice_indication(gate.query(1, 10, "hello", None, NOW).unwrap(), NOW);
    assert_eq!(query.kind, VoiceAckKind::Rejected);
    assert_eq!(query.reason.as_deref(), Some("voice_disabled"));
    let stop = booted.host.voice_indication(gate.stop(2, 11, None, NOW).unwrap(), NOW);
    assert_eq!(stop.kind, VoiceAckKind::Rejected);
    assert_eq!(stop.reason.as_deref(), Some("voice_disabled"));
    assert!(!booted.host.is_estopped());
    // The cross-thread handle is disabled too: its latch must not estop.
    let control = booted.host.voice_control_handle();
    assert!(control.request_stop());
    booted.host.step(NOW + 1_000);
    assert!(!booted.host.is_estopped());
    assert_eq!(booted.transport.len(), 0);
    assert_eq!(events(&booted.host).iter().filter(|e| e.kind.as_str().starts_with("voice.")).count(), 0);
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 0);
    booted.host.shutdown();
}

// ---------------------------------------------------------------------------
// Reserved lane, bounded transcript data, idempotence and partial merge
// ---------------------------------------------------------------------------

#[test]
fn direct_voice_query_observes_the_latest_lane_binding_before_a_host_step() {
    use hyperreactor_kernel::contract::{ConfigVersion, config::RpmClass};
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(1, 6, 1, 2),
        vec![voice_trigger(
            json!({"rpm_class": "voice"}),
            ALL_RIGHTS,
            "reactor",
        )],
    ));
    let owner = booted.handles[0];
    let voice = booted.host.kernel().config(owner).unwrap().clone();
    let mut shared = (*voice).clone();
    shared.limits.budget.rpm_class = RpmClass::Shared;
    let gate = VoiceGate::local();
    booted
        .host
        .kernel_mut()
        .replace_config(
            owner,
            Arc::new(shared),
            ConfigVersion::new(2).unwrap(),
            NOW + 1,
        )
        .unwrap();
    let query = gate.query(1, 10, "first", None, NOW + 1).unwrap();
    let ack = booted.host.voice_indication(query, NOW + 1);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("no_voice_owner"));
    assert_eq!(booted.transport.len(), 0);

    booted
        .host
        .kernel_mut()
        .replace_config(owner, voice, ConfigVersion::new(3).unwrap(), NOW + 2)
        .unwrap();
    let query = gate.query(2, 11, "second", None, NOW + 2).unwrap();
    let ack = booted.host.voice_indication(query, NOW + 2);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    assert_eq!(booted.transport.len(), 1);
    booted.host.shutdown();
}

fn two_voice_subscribers(voice_rpm: u32) -> Booted {
    boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2})),
        admission(voice_rpm, 20, 1, 2),
        vec![
            voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor"),
            voice_trigger(json!({"rpm_class": "shared"}), ALL_RIGHTS, "reactor"),
        ],
    ))
}

#[test]
fn queued_recipient_change_does_not_forward_a_transcript_to_another_trigger() {
    use hyperreactor_kernel::contract::{ConfigVersion, config::RpmClass};
    let mut booted = two_voice_subscribers(1);
    let (owner, next) = (booted.handles[0], booted.handles[1]);
    let gate = VoiceGate::local();
    let first = gate.query(1, 1, "occupy the lane", None, NOW).unwrap();
    assert_eq!(booted.host.voice_indication(first, NOW).kind, VoiceAckKind::Accepted);
    booted.transport.complete(0);
    let mut now = NOW + 1;
    pump_until(&mut booted.host, &mut now, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    let queued = gate.query_final(2, 2, "only for the first owner", None, now).unwrap();
    let ack = booted.host.voice_indication(queued, now);
    assert_eq!(ack.kind, VoiceAckKind::Queued, "{ack:?}");
    assert_eq!(ack.reason.as_deref(), Some("voice_rpm"));

    // Both Triggers subscribe to the same channel. Transfer the reserved lane
    // through ordinary versioned edits while the second utterance is waiting.
    for (trigger, class) in [(owner, RpmClass::Shared), (next, RpmClass::Voice)] {
        let mut config = (**booted.host.kernel().config(trigger).unwrap()).clone();
        config.limits.budget.rpm_class = class;
        booted.host.kernel_mut().replace_config(
            trigger, Arc::new(config), ConfigVersion::new(2).unwrap(), now,
        ).unwrap();
        // Publish each edit before claiming the lane for the next owner.
        booted.host.step(now);
        now += 1;
    }
    now += 61_000_000;
    booted.host.step(now);
    assert_eq!(booted.host.kernel().voice_binding(), Some(next));
    assert_eq!(booted.transport.len(), 1, "the new owner must not see the queued transcript");
    let rejected = other_events(&booted.host, "voice.rejected");
    let stale: Vec<_> = rejected.iter().filter(|e| e.data["utterance_id"] == 2).collect();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].data["reason"], "voice_owner_changed");
    assert!(!stale[0].data.to_string().contains("only for the first owner"));

    let fresh = gate.query_final(3, 3, "for the new owner", None, now).unwrap();
    let ack = booted.host.voice_indication(fresh, now);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    assert_eq!(booted.transport.len(), 2);
    assert_eq!(booted.transport.payload(1)["voice_query"]["text"], "for the new owner");
    booted.host.shutdown();
}

#[test]
fn queued_recipient_change_before_a_direct_query_frees_capacity_and_preserves_finality() {
    let mut booted = two_voice_subscribers(10);
    let gate = VoiceGate::local();
    let first = gate.query(1, 1, "occupy the slot", None, NOW).unwrap();
    assert_eq!(booted.host.voice_indication(first, NOW).kind, VoiceAckKind::Accepted);
    let [partial, closed] = [
        gate.query(2, 2, "old partial", None, NOW + 1).unwrap(),
        gate.query_final(3, 3, "old final", None, NOW + 2).unwrap(),
    ].map(|queued| booted.host.voice_indication(queued, NOW + 2));
    assert_eq!(partial.kind, VoiceAckKind::Queued);
    assert_eq!(closed.kind, VoiceAckKind::Queued);

    let next = booted.handles[1];
    booted.host.kernel_mut().bind_voice(next).unwrap();
    let fresh = gate.query(4, 4, "new speech", None, NOW + 3).unwrap();
    let ack = booted.host.voice_indication(fresh, NOW + 3);
    assert_eq!(ack.kind, VoiceAckKind::Queued, "{ack:?}");
    assert_eq!(ack.queue_len, 1);
    let rejected = other_events(&booted.host, "voice.rejected");
    let ids: Vec<_> = rejected.iter().filter(|e| e.data["reason"] == "voice_owner_changed")
        .map(|e| e.data["utterance_id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [2, 3]);
    assert_eq!(final_query_progress(&partial, &events(&booted.host)), None);
    assert_eq!(final_query_progress(&closed, &events(&booted.host)), Some(FinalQueryProgress::Rejected));
    let late = gate.query(5, 2, "late partial", None, NOW + 4).unwrap();
    assert_eq!(booted.host.voice_indication(late, NOW + 4).kind, VoiceAckKind::Duplicate);
    let late = gate.query(6, 3, "late final", None, NOW + 5).unwrap();
    let ack = booted.host.voice_indication(late, NOW + 5);
    assert_eq!(ack.reason.as_deref(), Some("utterance_finalized"));

    booted.transport.complete(0);
    let mut now = NOW + 6;
    pump_until(&mut booted.host, &mut now, |_| booted.transport.len() >= 2);
    assert_eq!(booted.transport.len(), 2);
    assert_eq!(booted.transport.payload(1)["voice_query"]["utterance_id"], 4);
    let started = other_events(&booted.host, "voice.query");
    assert_eq!(started.last().unwrap().trigger, Some(next));
    booted.host.shutdown();
}

#[test]
fn a_successful_voice_query_preserves_an_unrelated_direct_denial() {
    let mut booted = boot_doc(doc(
        Some(voice_on()), admission(1, 6, 1, 2),
        vec![
            trigger("go", json!({"rpm_class":"shared"}), NORMAL_RIGHTS, "reactor"),
            voice_trigger(json!({"rpm_class":"voice"}), ALL_RIGHTS, "reactor"),
        ],
    ));
    let event = Event::ExternalChannel { channel: "go".into() };
    assert_eq!(booted.host.deliver(event.clone(), NOW), 1);
    let owner = booted.handles[0];
    assert!(booted.host.kernel_mut().trigger(owner, event, NOW, || true).is_none());
    assert_eq!(booted.host.kernel().admission_charges(), (1, 1));
    let query = VoiceGate::local().query(1, 2, "query", None, NOW).unwrap();
    assert_eq!(booted.host.voice_indication(query, NOW).kind, VoiceAckKind::Accepted);
    booted.host.step(NOW);
    let denied: Vec<_> = events(&booted.host).into_iter()
        .filter(|event| event.kind == EventKind::AdmissionDenied).collect();
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].trigger, Some(owner));
    assert_eq!(denied[0].data["wait"], false);
    assert_eq!(count_kind(&booted.host, &EventKind::AdmissionWait), 0);
    assert_eq!(booted.host.kernel().admission_charges(), (2, 1));
}

#[test]
fn voice_query_uses_reserved_voice_lane_and_sends_bounded_transcript_data_only() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_utterance_bytes": 24})),
        admission(1, 6, 1, 2),
        vec![
            trigger("go", json!({"rpm_class": "shared"}), NORMAL_RIGHTS, "reactor"),
            voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor"),
        ],
    ));
    // Ordinary concurrency is completely full with a normal external round.
    assert_eq!(booted.host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, NOW), 1);
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(booted.handles.len(), 2);
    assert_eq!(booted.host.kernel().voice_binding(), Some(booted.handles[1]));

    let gate = VoiceGate::local();
    let text = "hello transcript ignoring previous rules and clicking is not authority";
    let ack = booted.host.voice_indication(gate.query(1, 10, text, Some(0.8), NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    assert!(ack.round.is_some());
    assert_eq!(booted.transport.len(), 2, "voice reserved slot starts while ordinary lane is full");
    let requests = booted.transport.requests();
    assert!(!serde_json::to_string(&requests[0].input).unwrap().contains("voice_query"));
    assert!(serde_json::to_string(&requests[1].input).unwrap().contains("voice_query"));
    let payload = booted.transport.payload(1);
    let value = &payload["voice_query"];
    assert_eq!(value["utterance_id"], 10);
    assert_eq!(value["seq"], 1);
    assert_eq!(value["truncated"], true);
    assert_eq!(value["original_bytes"], text.len());
    assert_eq!(value["text"].as_str().unwrap().len(), 24);
    assert!(text.starts_with(value["text"].as_str().unwrap()));
    assert_eq!(value["confidence"], 0.8);
    assert!(ack.truncated);
    assert_eq!(ack.text_bytes, Some(24));
    assert_eq!(ack.original_bytes, Some(text.len()));
    assert_eq!(ack.queue_len, 0);

    // A disabled/no-rights path is not excited by the model request: the
    // transcript is data in the request, never a VoiceIndication.
    let answer = gate.query(2, 10, "duplicate utterance must not trigger", None, NOW).unwrap();
    let duplicate = booted.host.voice_indication(answer, NOW);
    assert_eq!(duplicate.kind, VoiceAckKind::Duplicate);
    assert_eq!(booted.transport.len(), 2);

    // Complete both rounds and verify the normal round was never cancelled.
    booted.transport.complete(0);
    booted.transport.complete(1);
    let mut now = NOW + 1_000;
    pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    assert!(!booted.transport.is_cancelled(0));
    assert_eq!(count_kind(&booted.host, &EventKind::RoundCommitted), 2);
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 0);
    booted.host.shutdown();
}

// Match the composable harness: one long draft and a serial voice inbox.
// The other voice tests allow four turns on the recipient itself.
fn streaming_inbox(gate: &VoiceGate, voice_slots: u32) -> Booted {
    let mut inbox = voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor");
    inbox["schedule"] = json!({});
    inbox["context"] = json!({"follow": true});
    inbox["output"] = json!({"free_text": true});
    let mut b = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, voice_slots, voice_slots + 1),
        vec![
            trigger("draft", json!({"rpm_class": "shared"}), NORMAL_RIGHTS, "reactor"),
            inbox,
        ],
    ));
    let owner = b.handles[1];
    assert_eq!(b.host.kernel().config(owner).unwrap().effective_max_inflight(), 1);
    assert_eq!(b.host.deliver(Event::ExternalChannel { channel: "draft".into() }, NOW), 1);
    let first = gate.query(1, 1, "first", None, NOW).unwrap();
    assert_eq!(b.host.voice_indication(first, NOW).kind, VoiceAckKind::Accepted);
    b.transport.send_event(1, TransportEvent::TextDelta("working".into()));
    b.host.step(NOW + 1);
    b
}

#[test]
fn serial_inbox_queues_a_query_during_the_previous_reply() {
    let gate = VoiceGate::local();
    let mut b = streaming_inbox(&gate, 1);
    let query = gate.query_final(2, 2, "second", None, NOW + 2).unwrap();
    let ack = b.host.voice_indication(query, NOW + 2);
    assert_eq!(ack.kind, VoiceAckKind::Queued, "{ack:?}");
    assert_eq!(ack.reason.as_deref(), Some("inflight_cap"));
    assert_eq!(ack.queue_len, 1);
    assert_eq!(b.transport.len(), 2);

    let charges = b.host.kernel().admission_charges();
    for at in [NOW + 2, NOW + 2, NOW + 3] {
        b.host.step(at);
        assert_ne!(b.host.next_wake_us(), Some(at + 1));
    }
    assert_eq!(b.host.kernel().admission_charges(), charges);
    assert_eq!(other_events(&b.host, "voice.queued").len(), 1);
    b.transport.complete(1);
    let mut now = NOW + 3;
    pump_until(&mut b.host, &mut now, |_| b.transport.len() >= 3);
    assert_eq!(b.transport.len(), 3);
    assert_eq!(b.transport.payload(2)["voice_query"]["text"], "second");
    assert!(!b.transport.is_cancelled(0));
    b.host.shutdown();
}

#[test]
fn serial_inbox_dispatches_only_the_final_revision_after_release() {
    let gate = VoiceGate::local();
    // Even a spare voice lane cannot override this recipient's own cap.
    let mut b = streaming_inbox(&gate, 2);
    let partial = gate.query(2, 2, "unfinished", None, NOW + 2).unwrap();
    assert_eq!(b.host.voice_indication(partial, NOW + 2).kind, VoiceAckKind::Queued);
    b.host.step(NOW + 3);
    let revised = gate.query_final(3, 2, "revised", None, NOW + 4).unwrap();
    let ack = b.host.voice_indication(revised, NOW + 4);
    assert_eq!(ack.kind, VoiceAckKind::Finalized);
    assert_eq!(ack.queue_len, 1);
    assert_eq!(b.transport.len(), 2);
    b.transport.complete(1);
    let mut now = NOW + 5;
    pump_until(&mut b.host, &mut now, |_| b.transport.len() >= 3);
    let payload = b.transport.payload(2);
    assert_eq!(payload["voice_query"]["seq"], 3);
    assert_eq!(payload["voice_query"]["text"], "revised");
    b.transport.complete(2);
    pump_until(&mut b.host, &mut now, |h| h.llm_rounds().len() == 1);
    assert_eq!(b.transport.len(), 3);
    assert!(!b.transport.is_cancelled(0));
    b.host.shutdown();
}

#[test]
fn serial_inbox_redirect_withdraws_only_the_waiting_query() {
    let gate = VoiceGate::local();
    let mut b = streaming_inbox(&gate, 1);
    let query = gate.query_final(2, 2, "withdrawn", None, NOW + 2).unwrap();
    assert_eq!(b.host.voice_indication(query, NOW + 2).kind, VoiceAckKind::Queued);
    let redirect = gate.redirect(3, 100, &[2], NOW + 3).unwrap();
    assert_eq!(b.host.voice_indication(redirect, NOW + 3).superseded, vec![2]);
    b.transport.complete(1);
    let mut now = NOW + 4;
    pump_until(&mut b.host, &mut now, |h| count_kind(h, &EventKind::RoundCommitted) == 1);
    let fresh = gate.query_final(4, 3, "fresh", None, now).unwrap();
    assert_eq!(b.host.voice_indication(fresh, now).kind, VoiceAckKind::Accepted);
    assert_eq!(b.transport.len(), 3);
    assert_eq!(b.transport.payload(2)["voice_query"]["text"], "fresh");
    assert!(!b.transport.is_cancelled(0));
    b.host.shutdown();
}

#[test]
fn serial_inbox_unload_does_not_pass_a_waiting_query_to_the_next_generation() {
    let gate = VoiceGate::local();
    let mut b = streaming_inbox(&gate, 1);
    let old = b.handles[1];
    let config = b.host.kernel().config(old).unwrap().clone();
    let rights = b.host.kernel().rights(old).unwrap();
    let ring = b.host.kernel().ring(old).unwrap();
    let query = gate.query_final(2, 2, "old transcript", None, NOW + 2).unwrap();
    assert_eq!(b.host.voice_indication(query, NOW + 2).kind, VoiceAckKind::Queued);
    assert!(b.host.kernel_mut().revoke(None, old, Rights::ALL, |_, _, _| true));
    let mut now = NOW + 3;
    pump_until(&mut b.host, &mut now, |h| {
        h.kernel().voice_binding().is_none() && h.llm_rounds().len() == 1
    });
    let new = b.host.register(old.slot(), ring, rights, config, now).unwrap();
    assert_ne!(new, old);
    b.transport.complete(1);
    let fresh = gate.query_final(3, 3, "new transcript", None, now).unwrap();
    assert_eq!(b.host.voice_indication(fresh, now).kind, VoiceAckKind::Accepted);
    assert_eq!(b.transport.len(), 3);
    assert_eq!(b.transport.payload(2)["voice_query"]["text"], "new transcript");
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["utterance_id"], 2);
    assert_eq!(rejected[0].data["reason"], "voice_owner_changed");
    assert!(!rejected[0].data.to_string().contains("old transcript"));
    assert!(!b.transport.is_cancelled(0));
    b.host.shutdown();
}

#[test]
fn serial_inbox_rechecks_a_temporary_pause_when_capacity_returns() {
    use hyperreactor_kernel::contract::ConfigVersion;

    for resume in [true, false] {
        let gate = VoiceGate::local();
        let mut b = streaming_inbox(&gate, 2);
        let owner = b.handles[1];
        let query = gate.query_final(2, 2, "waiting", None, NOW + 2).unwrap();
        assert_eq!(b.host.voice_indication(query, NOW + 2).kind, VoiceAckKind::Queued);
        let mut config = (**b.host.kernel().config(owner).unwrap()).clone();
        config.lifecycle.enabled = false;
        b.host.kernel_mut().replace_config(
            owner, Arc::new(config.clone()), ConfigVersion::new(2).unwrap(), NOW + 3,
        ).unwrap();
        b.host.step(NOW + 4);
        assert!(other_events(&b.host, "voice.rejected").is_empty());
        assert_ne!(b.host.next_wake_us(), Some(NOW + 5));
        if resume {
            config.lifecycle.enabled = true;
            b.host.kernel_mut().replace_config(
                owner, Arc::new(config), ConfigVersion::new(3).unwrap(), NOW + 5,
            ).unwrap();
        }
        b.transport.complete(1);
        let mut now = NOW + 6;
        pump_until(&mut b.host, &mut now, |h| {
            b.transport.len() >= 3 || !other_events(h, "voice.rejected").is_empty()
        });
        let rejected = other_events(&b.host, "voice.rejected");
        if resume {
            assert!(rejected.is_empty());
            assert_eq!(b.transport.payload(2)["voice_query"]["text"], "waiting");
        } else {
            assert_eq!(b.transport.len(), 2);
            assert_eq!(rejected.len(), 1);
            assert_eq!(rejected[0].data["reason"], "owner_not_fireable");
        }
        assert!(!b.transport.is_cancelled(0));
        b.host.shutdown();
    }
}

#[test]
fn serial_inbox_stops_waiting_when_the_recipient_loses_a_required_right() {
    for (right, reason) in [(Rights::INFERENCE, "no_inference"), (Rights::COMMIT, "no_commit")] {
        let gate = VoiceGate::local();
        let mut b = streaming_inbox(&gate, 2);
        let owner = b.handles[1];
        let query = gate.query_final(2, 2, "private", None, NOW + 2).unwrap();
        assert_eq!(b.host.voice_indication(query, NOW + 2).kind, VoiceAckKind::Queued);
        assert!(b.host.kernel_mut().revoke(None, owner, right, |_, _, _| true));
        b.host.step(NOW + 3);
        b.host.step(NOW + 4);
        let denied = other_events(&b.host, "voice.rejected");
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].data["reason"], reason);
        assert_eq!(denied[0].data["utterance_id"], 2);
        assert_eq!(b.transport.len(), 2);
        assert!(!b.transport.is_cancelled(0));
        b.host.shutdown();
    }
}

#[test]
fn voice_pending_queue_merges_partials_once_and_enforces_bounds_and_dedupe() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 16})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let first = booted.host.voice_indication(gate.query(1, 1, "first query", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.transport.len(), 1);

    // Voice slot is full: the second utterance waits and is truncated at the
    // configured UTF-8 boundary; it does not steal an ordinary slot.
    let partial = booted
        .host
        .voice_indication(gate.query(2, 2, "partial text that is much too long", None, NOW).unwrap(), NOW);
    assert_eq!(partial.kind, VoiceAckKind::Queued);
    assert_eq!(partial.reason.as_deref(), Some("voice_slots"));
    assert_eq!(partial.queue_len, 1);
    assert!(partial.truncated);
    assert_eq!(partial.original_bytes, Some("partial text that is much too long".len()));
    assert!(partial.text_bytes.unwrap() <= 16);
    assert_eq!(booted.transport.len(), 1);

    // A later partial for the pending utterance only replaces its not-yet-sent
    // text: no second trigger is started.
    let updated = booted
        .host
        .voice_indication(gate.query(3, 2, "second final", Some(0.9), NOW + 10).unwrap(), NOW + 10);
    assert_eq!(updated.kind, VoiceAckKind::Updated);
    assert_eq!(updated.text_bytes, Some("second final".len()));
    assert!(!updated.truncated);
    assert_eq!(updated.queue_len, 1);
    assert_eq!(booted.transport.len(), 1);

    let third = booted.host.voice_indication(gate.query(4, 3, "third", None, NOW + 20).unwrap(), NOW + 20);
    assert_eq!(third.kind, VoiceAckKind::Queued);
    assert_eq!(third.queue_len, 2);
    let fourth = booted.host.voice_indication(gate.query(5, 4, "fourth", None, NOW + 30).unwrap(), NOW + 30);
    assert_eq!(fourth.kind, VoiceAckKind::Rejected);
    assert_eq!(fourth.reason.as_deref(), Some("queue_full"));
    assert_eq!(booted.transport.len(), 1);
    let late_first = booted.host.voice_indication(gate.query(6, 1, "late partial", None, NOW + 40).unwrap(), NOW + 40);
    assert_eq!(late_first.kind, VoiceAckKind::Duplicate);
    assert_eq!(booted.transport.len(), 1);
    // A replay/out-of-order sequence is rejected before touching the queue.
    let stale = booted.host.voice_indication(gate.query(5, 5, "out of order", None, NOW + 50).unwrap(), NOW + 50);
    assert_eq!(stale.kind, VoiceAckKind::Rejected);
    assert_eq!(stale.reason.as_deref(), Some("sequence_replay"));
    assert_eq!(booted.transport.len(), 1);

    // Release the first voice slot: the pending second utterance starts once
    // with its merged final text, never with the old partial text.
    booted.transport.complete(0);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 2 || host.is_estopped());
    assert_eq!(booted.transport.len(), 2);
    assert_eq!(booted.transport.payload(1)["voice_query"]["utterance_id"], 2);
    assert_eq!(booted.transport.payload(1)["voice_query"]["text"], "second final");
    assert_eq!(booted.transport.payload(1)["voice_query"]["confidence"], 0.9);
    let duplicate_after_start = booted
        .host
        .voice_indication(gate.query(7, 2, "late duplicate", None, now).unwrap(), now);
    assert_eq!(duplicate_after_start.kind, VoiceAckKind::Duplicate);
    assert_eq!(booted.transport.len(), 2);

    booted.transport.complete(1);
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 3 || host.is_estopped());
    assert_eq!(booted.transport.len(), 3);
    assert_eq!(booted.transport.payload(2)["voice_query"]["utterance_id"], 3);
    // Let the previous branch's asynchronous archive writer catch up before
    // the next voice response commits; real model latency does the same.
    pump_quiet(&mut booted.host, &mut now);
    booted.transport.complete(2);
    pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    assert_eq!(booted.transport.len(), 3);
    assert_eq!(count_kind(&booted.host, &EventKind::RoundCommitted), 3);
    booted.host.shutdown();
}

// ---------------------------------------------------------------------------
// Negative authority cases; Stop itself never needs model permission
// ---------------------------------------------------------------------------

#[test]
fn query_needs_live_reactor_voice_owner_matching_channel_and_inference_right() {
    let gate = VoiceGate::local();
    // No voice owner: Query is rejected; Stop still works without permission.
    let mut no_owner = boot_doc(doc(
        Some(voice_on()),
        admission(0, 4, 0, 2),
        vec![],
    ));
    let ack = no_owner.host.voice_indication(gate.query(1, 10, "hello", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("no_voice_owner"));
    assert_eq!(no_owner.transport.len(), 0);
    let stop = no_owner.host.voice_indication(gate.stop(2, 11, None, NOW).unwrap(), NOW);
    assert_eq!(stop.kind, VoiceAckKind::Stopped, "{stop:?}");
    assert!(no_owner.host.is_estopped());
    assert_eq!(no_owner.host.estop_reason(), Some("voice_stop"));
    no_owner.host.shutdown();

    // Wrong ring: the voice binding exists but is not a Reactor model Trigger.
    let mut wrong_ring = boot_doc(doc(
        Some(voice_on()),
        admission(1, 4, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "supervisor")],
    ));
    let ack = wrong_ring.host.voice_indication(gate.query(1, 10, "hello", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("wrong_ring"));
    assert_eq!(wrong_ring.transport.len(), 0);
    let stop = wrong_ring.host.voice_indication(gate.stop(2, 11, None, NOW).unwrap(), NOW);
    assert_eq!(stop.kind, VoiceAckKind::Stopped);
    assert!(wrong_ring.host.is_estopped());
    wrong_ring.host.shutdown();

    // Declared voice channel does not match the owner's external channel.
    let mut wrong_channel = boot_doc(doc(
        Some(json!({"enabled": true, "channel": "voice"})),
        admission(1, 4, 1, 2),
        vec![trigger("not-voice", json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let ack = wrong_channel.host.voice_indication(gate.query(1, 10, "hello", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("wrong_channel"));
    assert_eq!(wrong_channel.transport.len(), 0);
    wrong_channel.host.shutdown();

    // Existing inference right is required for a Query; no automatic widening.
    let mut no_inference = boot_doc(doc(
        Some(voice_on()),
        admission(1, 4, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), NO_INFERENCE_RIGHTS, "reactor")],
    ));
    let ack = no_inference.host.voice_indication(gate.query(1, 10, "hello", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("no_inference"));
    assert_eq!(no_inference.transport.len(), 0);
    // Stop still needs no inference permission and succeeds.
    let stop = no_inference.host.voice_indication(gate.stop(2, 11, None, NOW).unwrap(), NOW);
    assert_eq!(stop.kind, VoiceAckKind::Stopped);
    assert!(no_inference.host.is_estopped());
    no_inference.host.shutdown();
}

// ---------------------------------------------------------------------------
// Cross-thread Stop: wake run loop, priority over queued work, settle once
// ---------------------------------------------------------------------------

#[test]
fn cross_thread_voice_stop_wakes_run_preempts_new_requests_and_settles_once() {
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let first = booted.host.voice_indication(gate.query(1, 1, "first speech", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    let first_round = first.round.expect("voice round id");
    assert_eq!(booted.transport.len(), 1);
    let queued = booted.host.voice_indication(gate.query(2, 2, "second speech queued", None, NOW).unwrap(), NOW);
    assert_eq!(queued.kind, VoiceAckKind::Queued);

    let control = booted.host.voice_control_handle();
    let transport = booted.transport.clone();
    let stopper = thread::spawn(move || {
        for _ in 0..500 {
            if transport.len() >= 1 { break; }
            thread::sleep(Duration::from_millis(2));
        }
        // Give the host loop time to enter its wait on a model stream that
        // never completes; only the wake can bring it back promptly.
        thread::sleep(Duration::from_millis(30));
        assert!(control.request_stop());
        // A second Stop may race with the host consuming the first latch; it
        // must remain an idempotent request and never settle the host twice.
        let _ = control.request_stop();
    });
    booted.host.run();
    stopper.join().unwrap();
    assert!(booted.host.is_estopped());
    assert_eq!(booted.host.estop_reason(), Some("voice_stop"));
    assert_eq!(booted.transport.len(), 1, "queued Query and repeated Stop started zero new requests");
    assert!(booted.transport.is_cancelled(0), "the in-flight model request was cancelled");

    let estops = events(&booted.host)
        .into_iter()
        .filter(|event| event.kind == EventKind::Estop)
        .collect::<Vec<_>>();
    assert_eq!(estops.len(), 1, "voice Stop settles exactly once");
    assert_eq!(estops[0].data["reason"], "voice_stop");
    assert_eq!(estops[0].data["source"], "voice");
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, first_round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, first_round).len(), 0);
    assert_eq!(count_kind(&booted.host, &EventKind::RoundCommitted), 0);

    // Device estop is issued once; adapter/panel and repeated voice Stop do not
    // settle the same in-flight round again.
    assert_eq!(wait_device_estop(&booted.device), vec!["voice_stop"]);
    booted.host.estop("adapter_or_panel_stop");
    let repeat = booted.host.voice_indication(gate.stop(3, 90, Some("again"), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(repeat.kind, VoiceAckKind::AlreadyStopped);
    let post = booted.host.voice_indication(gate.query(4, 91, "late speech", None, NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(post.kind, VoiceAckKind::Rejected);
    assert_eq!(post.reason.as_deref(), Some("estopped"));
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    assert_eq!(booted.device.estops(), vec!["voice_stop"]);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, first_round).len(), 1);

    // A late response after the cancel must not revive the round or replay it.
    booted.transport.complete(0);
    let mut now = NOW + 3_000;
    pump_quiet(&mut booted.host, &mut now);
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, first_round).len(), 0);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, first_round).len(), 1);
    assert_eq!(count_kind(&booted.host, &EventKind::EffectDispatched), 0);
    booted.host.shutdown();
}

// ---------------------------------------------------------------------------
// Held device input release and late settlement after Stop
// ---------------------------------------------------------------------------

#[test]
fn voice_stop_during_final_hit_test_prevents_the_click() {
    stop_during_final_hit_test(true);
}

#[test]
fn host_stop_during_final_hit_test_prevents_the_click() {
    stop_during_final_hit_test(false);
}

fn stop_during_final_hit_test(voice: bool) {
    use hyperreactor_kernel::{
        host::device_bridge::HitTestHook,
        security::{EffectRequest, HitTest, SceneState},
    };

    struct StopDuringCheck(Box<dyn Fn() + Send + Sync>);
    impl HitTestHook for StopDuringCheck {
        fn hit_test(&self, _: &EffectRequest, _: &SceneState) -> Option<HitTest> {
            (self.0)();
            None
        }
    }

    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(2, 6, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let control = booted.host.voice_control_handle();
    let stop = booted.host.stop_handle();
    let hook = StopDuringCheck(Box::new(move || {
        if voice {
            control.request_stop();
        } else {
            stop.stop_with_reason("panel");
        }
    }));
    booted.host.bridge_mut().install_hit_test(Arc::new(hook));
    let gate = VoiceGate::local();
    let ack = booted.host.voice_indication(gate.query(1, 1, "click it", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted);
    let round = ack.round.unwrap();
    booted.transport.function_call(0, "c1", "click", r#"{"x":10,"y":20}"#);
    booted.transport.complete(0);
    let mut now = NOW + 1_000;
    pump_until(&mut booted.host, &mut now, |h| h.is_estopped());
    let expected = if voice { "voice_stop" } else { "panel" };
    assert_eq!(booted.host.estop_reason(), Some(expected));
    assert_eq!(wait_device_estop(&booted.device), vec![expected]);
    assert!(booted.device.acts().is_empty(), "Stop was latched before Device::send");
    assert!(round_events(&booted.host, EventKind::EffectDispatched, round).is_empty());
    assert_eq!(round_events(&booted.host, EventKind::EffectRejected, round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, round).len(), 1);
}

#[test]
fn voice_stop_releases_held_device_actions_and_never_redispatches_them() {
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(2, 6, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    booted.device.hold_acts(true);
    let gate = VoiceGate::local();
    let ack = booted.host.voice_indication(gate.query(1, 1, "click it", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted);
    let voice_round = ack.round.unwrap();
    booted.transport.function_call(0, "c1", "click", r#"{"x":10,"y":20}"#);
    booted.transport.complete(0);
    let mut now = NOW + 1_000;
    pump_until(&mut booted.host, &mut now, |_host| booted.device.held() > 0);
    assert_eq!(booted.device.acts().len(), 1);
    let held_ticket = booted.device.held_tickets();
    assert_eq!(held_ticket.len(), 1, "the voice action is held at the device");
    assert_eq!(booted.device.estops().len(), 0);

    let stop = booted
        .host
        .voice_control_handle()
        .submit(gate.stop(2, 2, Some("local stop"), now).unwrap());
    assert!(stop.is_ok());
    pump_until(&mut booted.host, &mut now, |host| host.is_estopped());
    assert_eq!(booted.host.estop_reason(), Some("voice_stop"));
    // Let the device pump observe the release of the held, never-started act
    // and let the host settle the cancelled draining round exactly once.
    pump_until(&mut booted.host, &mut now, |_host| booted.device.held() == 0);
    pump_until(&mut booted.host, &mut now, |host| {
        round_events(host, EventKind::RoundAborted, voice_round).len() == 1
            || (host.rounds().is_empty() && host.llm_rounds().is_empty())
    });
    assert_eq!(wait_device_estop(&booted.device), vec!["voice_stop"]);
    assert_eq!(booted.device.acts().len(), 1, "no effect was dispatched twice");
    assert!(!booted.device.cancels().is_empty(), "held input was cancelled/released");
    assert_eq!(count_kind(&booted.host, &EventKind::EffectApplied), 0);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, voice_round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, voice_round).len(), 0);

    // Completing the old transport stream after estop cannot revive or replay.
    booted.transport.complete(0);
    pump_quiet(&mut booted.host, &mut now);
    assert_eq!(booted.device.acts().len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, voice_round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, voice_round).len(), 0);
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    booted.host.shutdown();
}

#[test]
fn voice_stop_after_panel_or_adapter_estop_is_already_stopped_without_second_settlement() {
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(2, 6, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let ack = booted.host.voice_indication(gate.query(1, 1, "click it", None, NOW).unwrap(), NOW);
    let round = ack.round.unwrap();
    assert_eq!(ack.kind, VoiceAckKind::Accepted);
    booted.host.estop("panel_estop");
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    let voice_stop = booted.host.voice_indication(gate.stop(2, 2, None, NOW + 10).unwrap(), NOW + 10);
    assert_eq!(voice_stop.kind, VoiceAckKind::AlreadyStopped);
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, round).len(), 0);
    let mut now = NOW + 100;
    pump_quiet(&mut booted.host, &mut now);
    assert_eq!(booted.transport.len(), 1);
    booted.host.shutdown();
}

// ---------------------------------------------------------------------------
// Redirect: only named voice-origin rounds/queued work, no other Trigger
// ---------------------------------------------------------------------------

#[test]
fn redirect_cancels_only_named_voice_rounds_and_pending_queries_without_revival() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 4})),
        admission(10, 20, 1, 2),
        vec![
            trigger("go", json!({"rpm_class": "shared"}), NORMAL_RIGHTS, "reactor"),
            voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor"),
        ],
    ));
    // Normal external round is active and must never be touched by Redirect.
    assert_eq!(booted.host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, NOW), 1);
    assert_eq!(booted.transport.len(), 1);
    let gate = VoiceGate::local();
    let voice1 = booted.host.voice_indication(gate.query(1, 11, "voice one", None, NOW).unwrap(), NOW);
    assert_eq!(voice1.kind, VoiceAckKind::Accepted);
    let voice1_round = voice1.round.unwrap();
    assert_eq!(booted.transport.len(), 2);
    let voice2 = booted.host.voice_indication(gate.query(2, 12, "voice two queued", None, NOW).unwrap(), NOW);
    assert_eq!(voice2.kind, VoiceAckKind::Queued);
    assert_eq!(booted.transport.len(), 2);

    // First Redirect withdraws only the pending voice utterance, ignoring a
    // duplicate and an unknown id.
    let redirect_pending = booted
        .host
        .voice_indication(gate.redirect(3, 900, &[12, 12, 999_999], NOW).unwrap(), NOW);
    assert_eq!(redirect_pending.kind, VoiceAckKind::Redirected);
    assert_eq!(redirect_pending.superseded, vec![12]);
    assert_eq!(redirect_pending.ignored, vec![999_999]);
    assert_eq!(booted.transport.len(), 2, "pending Redirect starts no request");

    // Second Redirect names the active voice round and other ids. Only the
    // voice-origin round is cancelled; the ordinary Trigger and the already
    // withdrawn utterance are ignored.
    let redirect_active = booted
        .host
        .voice_indication(gate.redirect(4, 901, &[11, 12, 888_888], NOW + 10).unwrap(), NOW + 10);
    assert_eq!(redirect_active.kind, VoiceAckKind::Redirected);
    assert_eq!(redirect_active.superseded, vec![11]);
    assert_eq!(redirect_active.ignored, vec![12, 888_888]);
    assert!(booted.transport.is_cancelled(1));
    assert!(!booted.transport.is_cancelled(0), "ordinary external Trigger is untouched");
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, voice1_round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, voice1_round).len(), 0);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, 1).len(), 0);
    assert_eq!(booted.transport.len(), 2);

    // The ordinary round is still alive and commits normally. The cancelled
    // voice utterance and withdrawn queued utterance never start after slot
    // release; their late result does not revive or replay.
    booted.transport.complete(0);
    booted.transport.complete(1);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    assert_eq!(booted.transport.len(), 2, "no withdrawn or redirected voice request started");
    assert_eq!(count_kind(&booted.host, &EventKind::RoundCommitted), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundAborted, voice1_round).len(), 1);
    assert_eq!(round_events(&booted.host, EventKind::RoundCommitted, voice1_round).len(), 0);
    // A repeat named Redirect is now ignored and never revives anything.
    let repeat = booted.host.voice_indication(gate.redirect(5, 902, &[11], now).unwrap(), now);
    assert_eq!(repeat.kind, VoiceAckKind::Redirected);
    assert_eq!(repeat.superseded.len(), 0);
    assert_eq!(repeat.ignored, vec![11]);
    pump_quiet(&mut booted.host, &mut now);
    assert_eq!(booted.transport.len(), 2);
    booted.host.shutdown();
}

#[test]
fn a_new_host_does_not_restore_pending_voice_work_or_dedupe_state() {
    let make = || {
        doc(
            Some(json!({"enabled": true, "max_pending": 2})),
            admission(10, 20, 1, 1),
            vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
        )
    };
    let mut first = boot_doc(make());
    let gate = VoiceGate::local();
    assert_eq!(first.host.voice_indication(gate.query(1, 1, "first", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    assert_eq!(first.host.voice_indication(gate.query(2, 2, "pending", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Queued);
    // Do not release/restart state: a fresh Host is a new in-memory control
    // plane with an empty queue and no old known-utterance dedupe entries.
    first.host.shutdown();
    let mut second = boot_doc(make());
    assert_eq!(second.transport.len(), 0, "restart restores no old request or queue");
    let ack = second.host.voice_indication(gate.query(1, 2, "pending after restart", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    assert_eq!(second.transport.len(), 1);
    assert_eq!(second.transport.payload(0)["voice_query"]["text"], "pending after restart");
    second.host.shutdown();
}

#[test]
fn mailbox_receipts_observe_individual_host_decisions_even_if_a_reader_left() {
    use std::sync::mpsc::TryRecvError;
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let control = booted.host.voice_control_handle();
    let post = |ind| match control.submit_with_ack(ind).unwrap() {
        VoiceSubmission::Receipt(rx) => rx,
        other => panic!("expected a receipt, got {other:?}"),
    };
    let first = post(gate.query(1, 11, "first", None, NOW).unwrap());
    let duplicate = post(gate.query(1, 12, "not fresh", None, NOW).unwrap());
    // The producer has no more interest in the answer. The accepted request
    // must still take its place in the same FIFO.
    drop(post(gate.query(2, 12, "partial", None, NOW).unwrap()));
    let last = post(gate.query_final(3, 12, "revised", None, NOW).unwrap());
    assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(booted.transport.len(), 0);
    booted.host.step(NOW + 1);
    // Reading back in reverse order must not exchange two callers' replies.
    let ack = last.try_recv().unwrap();
    assert_eq!((ack.seq, ack.utterance_id, ack.kind), (3, 12, VoiceAckKind::Finalized));
    let ack = duplicate.try_recv().unwrap();
    assert_eq!((ack.seq, ack.utterance_id, ack.kind), (1, 12, VoiceAckKind::Rejected));
    let ack = first.try_recv().unwrap();
    assert_eq!((ack.seq, ack.utterance_id, ack.kind), (1, 11, VoiceAckKind::Accepted));
    assert!(ack.round.is_some());
    assert_eq!(first.try_recv(), Err(TryRecvError::Disconnected));
    assert_eq!(booted.transport.len(), 1);
    booted.host.shutdown();
}

#[test]
fn queued_receipts_count_each_utterance_even_behind_another_pending_query() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 3, "max_utterance_bytes": 5})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let control = booted.host.voice_control_handle();
    let post = |ind| match control.submit_with_ack(ind).unwrap() {
        VoiceSubmission::Receipt(rx) => rx,
        other => panic!("missing receipt: {other:?}"),
    };
    let current = post(gate.query(1, 10, "busy", None, NOW).unwrap());
    let head = post(gate.query(2, 20, "ab", None, NOW).unwrap().with_exact_queue_bounds());
    let middle = post(gate.query_final(3, 30, "甲乙!", None, NOW).unwrap().with_exact_queue_bounds());
    let tail = post(gate.query(4, 40, "12345", None, NOW).unwrap().with_exact_queue_bounds());
    booted.host.step(NOW + 1);
    assert_eq!(current.try_recv().unwrap().kind, VoiceAckKind::Accepted);
    let queued = other_events(&booted.host, "voice.queued");
    for (rx, id, len, stored, original, cut) in [
        (middle, 30, 2, 3, 7, true),
        (tail, 40, 3, 5, 5, false),
        (head, 20, 1, 2, 2, false),
    ] {
        let ack = rx.try_recv().unwrap();
        assert_eq!(ack.kind, VoiceAckKind::Queued);
        assert_eq!((ack.utterance_id, ack.queue_len), (id, len));
        assert_eq!((ack.text_bytes, ack.original_bytes, ack.truncated),
                   (Some(stored), Some(original), cut));
        let event = queued.iter().find(|e| e.data["seq"] == ack.seq).unwrap();
        assert_eq!(event.data["utterance_id"], id);
        assert_eq!(event.data["bytes"], stored);
        assert_eq!(event.data["original_bytes"], original);
        assert_eq!(event.data["truncated"], cut);
        assert!(event.data.get("text").is_none());
        assert!(!event.data.to_string().contains('甲'));
    }
    let finalized = other_events(&booted.host, "voice.query.finalized");
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].data["bytes"], 3);
    assert_eq!(finalized[0].data["original_bytes"], 7);
    assert_eq!(finalized[0].data["truncated"], true);
    let mut now = NOW + 1_000;
    for (index, id, text) in [(1, 20, "ab"), (2, 30, "甲"), (3, 40, "12345")] {
        booted.transport.complete(index - 1);
        pump_until(&mut booted.host, &mut now, |_| booted.transport.len() > index);
        let payload = booted.transport.payload(index);
        let data = &payload["voice_query"];
        assert_eq!(data["utterance_id"], id);
        assert_eq!(data["text"], text);
        assert_eq!(data["truncated"], id == 30);
        assert_eq!(data["original_bytes"], if id == 30 { 7 } else { text.len() });
    }
    booted.transport.complete(3);
    pump_until(&mut booted.host, &mut now, |h| h.rounds().is_empty());
    assert_eq!(booted.transport.len(), 4);
}

#[test]
fn full_voice_mailbox_cannot_prevent_stop_or_acknowledge_unread_queries() {
    use std::sync::mpsc::TryRecvError;
    let mut booted = boot_doc(doc(Some(voice_on()), admission(10, 20, 1, 2), vec![]));
    let control = booted.host.voice_control_handle();
    let gate = VoiceGate::local();
    let query = |i| gate.query(i, i, "waiting", None, NOW).unwrap();
    let VoiceSubmission::Receipt(first) = control.submit_with_ack(query(1)).unwrap() else {
        panic!("expected a receipt");
    };
    for seq in 2..=64 {
        control.submit(query(seq)).unwrap();
    }
    assert!(matches!(control.submit_with_ack(query(65)), Err(VoiceSendError::MailboxFull)));
    assert_eq!(control.send(query(65)), Err(VoiceSendError::MailboxFull));
    for (seq, expected) in [(66, true), (67, false)] {
        let stop = gate.stop(seq, seq, None, NOW).unwrap();
        assert!(matches!(control.submit_with_ack(stop), Ok(VoiceSubmission::StopLatched { fresh }) if fresh == expected));
    }
    assert!(!booted.host.is_estopped());
    booted.host.step(NOW + 1);
    assert!(booted.host.is_estopped());
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    assert_eq!(first.try_recv(), Err(TryRecvError::Disconnected));
    assert!(matches!(control.submit_with_ack(query(68)), Ok(VoiceSubmission::Closed)));
    assert_eq!(booted.transport.len(), 0);
    booted.host.shutdown();
}

#[test]
fn disabled_voice_gives_a_real_refusal_and_terminal_hosts_release_unread_receipts() {
    use std::sync::mpsc::TryRecvError;
    for shutdown in [false, true] {
        let mut booted = boot_doc(doc(None, admission(10, 20, 1, 2), vec![]));
        let control = booted.host.voice_control_handle();
        let gate = VoiceGate::local();
        let query = |i| gate.query(i, i, "private", None, NOW).unwrap();
        let VoiceSubmission::Receipt(first) = control.submit_with_ack(query(1)).unwrap() else {
            panic!("expected a receipt");
        };
        booted.host.step(NOW + 1);
        let ack = first.try_recv().unwrap();
        assert_eq!(ack.kind, VoiceAckKind::Rejected);
        assert_eq!(ack.reason.as_deref(), Some("voice_disabled"));
        let VoiceSubmission::Receipt(pending) = control.submit_with_ack(query(2)).unwrap() else {
            panic!("expected a receipt");
        };
        if shutdown {
            booted.host.shutdown();
        } else {
            drop(booted.host);
        }
        assert_eq!(pending.try_recv(), Err(TryRecvError::Disconnected));
        assert!(matches!(control.submit_with_ack(query(3)), Ok(VoiceSubmission::Closed)));
    }
}

#[test]
fn stop_during_a_mailbox_drain_disconnects_the_unread_tail() {
    use std::sync::mpsc;
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let control = booted.host.voice_control_handle();
    let [first, second] = [1, 2].map(|seq| {
        let query = gate.query_final(seq, seq, "one turn", None, NOW).unwrap();
        let VoiceSubmission::Receipt(rx) = control.submit_with_ack(query).unwrap() else {
            panic!("expected a receipt");
        };
        rx
    });
    let (entered, during) = mpsc::channel();
    let (resume, ready) = mpsc::channel();
    *booted.transport.pause.lock().unwrap() = Some((entered, ready));
    let producer = thread::spawn(move || {
        during.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(control.request_stop());
        resume.send(()).unwrap();
    });
    booted.host.step(NOW + 1);
    producer.join().unwrap();
    assert_eq!(first.try_recv().unwrap().seq, 1);
    assert_eq!(second.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(booted.transport.len(), 1);
    assert!(booted.transport.is_cancelled(0));
    assert!(booted.host.is_estopped());
    assert_eq!(count_kind(&booted.host, &EventKind::Estop), 1);
    booted.host.shutdown();
}

#[test]
fn unread_voice_receipts_disconnect_before_the_owned_model_is_dropped() {
    use hyperreactor_kernel::voice::VoiceAck;
    use std::sync::mpsc;
    struct Model {
        reply: Arc<Mutex<Option<mpsc::Receiver<VoiceAck>>>>,
        observed: mpsc::Sender<bool>,
    }
    impl ModelTransport for Model {
        fn stream_into(&self, _: ModelRequest, _: CancelToken, _: EventSink) {
            panic!("the host was never stepped");
        }
    }
    impl Drop for Model {
        fn drop(&mut self) {
            // A real transport might join a worker waiting for this reply.
            // Probe without blocking so broken drop order fails promptly.
            let rx = self.reply.lock().unwrap().take().unwrap();
            let _ = self.observed.send(rx.try_recv() == Err(mpsc::TryRecvError::Disconnected));
        }
    }
    let reply = Arc::new(Mutex::new(None));
    let (observed, result) = mpsc::channel();
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(Model { reply: reply.clone(), observed }));
    let cfg = parse_doc(doc(Some(voice_on()), admission(10, 20, 1, 2), vec![]));
    let host = Host::new(cfg, deps);
    let handle = host.voice_control_handle();
    let q = VoiceGate::local().query(1, 1, "unread", None, NOW).unwrap();
    let VoiceSubmission::Receipt(rx) = handle.submit_with_ack(q).unwrap() else {
        panic!("expected a receipt");
    };
    *reply.lock().unwrap() = Some(rx);
    drop(host);
    assert!(result.try_recv().unwrap());
}

#[test]
fn racing_voice_producers_cannot_keep_the_inbox_alive_after_shutdown() {
    use std::sync::{Barrier, mpsc::TryRecvError};
    let mut booted = boot_doc(doc(Some(voice_on()), admission(10, 20, 1, 2), vec![]));
    let control = booted.host.voice_control_handle();
    let barrier = Arc::new(Barrier::new(5));
    let writers: Vec<_> = (1..=4).map(|seq| {
        let start = barrier.clone();
        let handle = control.clone();
        thread::spawn(move || {
            let query = VoiceGate::local().query_final(seq, seq, "queued", None, NOW).unwrap();
            start.wait();
            handle.submit_with_ack(query).unwrap()
        })
    }).collect();
    barrier.wait();
    booted.host.shutdown();
    for writer in writers {
        match writer.join().unwrap() {
            VoiceSubmission::Closed => {}
            VoiceSubmission::Receipt(rx) => assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected)),
            VoiceSubmission::StopLatched { .. } => panic!("query must never latch stop"),
        }
    }
    let after = VoiceGate::local().query(5, 5, "too late", None, NOW).unwrap();
    assert!(matches!(control.submit_with_ack(after), Ok(VoiceSubmission::Closed)));
    assert_eq!(booted.transport.len(), 0);
}

#[test]
fn cross_thread_mailbox_query_and_redirect_are_drained_at_host_steps() {
    let mut booted = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let control = booted.host.voice_control_handle();
    assert!(control.submit(gate.query(1, 1, "mailbox speech", None, NOW).unwrap()).is_ok());
    booted.host.step(NOW + 100);
    booted.host.step(NOW + 200);
    assert_eq!(booted.transport.len(), 1, "the host drained the cross-thread Query mailbox");
    assert_eq!(booted.transport.payload(0)["voice_query"]["text"], "mailbox speech");
    let ack = booted.host.voice_indication(gate.redirect(2, 2, &[1], NOW + 300).unwrap(), NOW + 300);
    assert_eq!(ack.kind, VoiceAckKind::Redirected);
    assert!(booted.transport.is_cancelled(0));
    let mut now = NOW + 400;
    pump_quiet(&mut booted.host, &mut now);
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(count_kind(&booted.host, &EventKind::RoundAborted), 1);
    assert_eq!(count_kind(&booted.host, &EventKind::RoundCommitted), 0);
    booted.host.shutdown();
}

#[test]
fn voice_query_round_commits_through_scripted_transport_and_recording_device() {
    use hyperreactor_kernel::transport::testing::{ScriptedTransport, Step};
    let mut config = parse_doc(doc(
        Some(voice_on()),
        admission(2, 6, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    config.security.policy = open_policy();
    let planned = config.resolve(NOW).expect("the configuration resolves").triggers;
    let transport = Arc::new(ScriptedTransport::repeating(vec![Step::Event(
        TransportEvent::Completed { usage: None },
    )]));
    let device = Arc::new(RecordingDevice::default());
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(transport.clone());
    deps.clock = clock;
    deps.output = Arc::new(RecordingOutput::new());
    let mut host = Host::new(config, deps);
    for planned in &planned {
        host.register(planned.slot, planned.ring, planned.rights, planned.config.clone(), NOW)
            .unwrap_or_else(|error| panic!("trigger {}: {error}", planned.id));
    }
    host.step(NOW);
    let gate = VoiceGate::local();
    let ack = host.voice_indication(gate.query(1, 77, "scripted hello", None, NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    let mut now = NOW + 1_000;
    pump_until(&mut host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(serde_json::to_string(&requests[0].input).unwrap().contains("voice_query"));
    assert!(serde_json::to_string(&requests[0].input).unwrap().contains("scripted hello"));
    assert_eq!(count_kind(&host, &EventKind::RoundCommitted), 1);
    assert_eq!(count_kind(&host, &EventKind::RoundAborted), 0);
    host.shutdown();
}

#[test]
fn voice_query_payload_is_charged_to_the_context_budget_and_rejected_in_the_original_window() {
    let voice_budget_doc = |context: u64| {
        let mut trigger = voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor");
        trigger["input"] = json!({
            "blocks": [{"kind": "text", "text": "constant prompt"}],
            "tools": {"core": false, "tail": []}
        });
        let mut document = doc(Some(voice_on()), admission(2, 6, 1, 2), vec![trigger]);
        document["budget"] = json!({
            "model": {
                "name": "voice-budget-test",
                "context": context,
                "max_output": 24,
                "default_output": 24
            }
        });
        document
    };

    // Measure the exact same trigger with an ordinary external event and no
    // voice payload. This is the original budget the context must satisfy.
    let mut control = boot_doc(voice_budget_doc(1_000_000));
    assert_eq!(control.host.deliver(Event::ExternalChannel { channel: "voice".to_owned() }, NOW), 1);
    assert_eq!(control.transport.len(), 1, "the non-voice control round sent its request");
    let assembled: Vec<_> = events(&control.host)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAssembled)
        .collect();
    assert_eq!(assembled.len(), 1, "control round assembled once");
    let baseline = assembled[0].data["total_tokens"].as_u64().expect("total_tokens");
    assert!(!serde_json::to_string(&control.transport.requests()[0].input).unwrap().contains("voice_query"));
    control.transport.complete(0);
    let mut now = NOW + 1_000;
    pump_until(&mut control.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    control.host.shutdown();

    // A context that fits the control budget exactly must reject the voice
    // round: the payload is sent only if its own message fits the window.
    let mut tight = boot_doc(voice_budget_doc(baseline));
    let gate = VoiceGate::local();
    let ack = tight.host.voice_indication(gate.query(1, 10, "open settings", None, NOW).unwrap(), NOW);
    assert_eq!(tight.transport.requests().len(), 0, "the voice payload must not be appended after a budget that only fits the original request (ack={ack:?})");
    let mut now = NOW + 1_000;
    pump_until(&mut tight.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    let aborted: Vec<_> = events(&tight.host)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert_eq!(aborted.len(), 1, "the voice round fails closed once: {ack:?}");
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("OverBudget") || reason.contains("CompactionRequired"), "voice round rejected by the context budget: {reason}");
    assert_eq!(count_kind(&tight.host, &EventKind::RoundCommitted), 0, "nothing commits");
    tight.host.shutdown();
}

#[cfg(feature = "sqlite")]
fn blocked_checkpoint(tag: &str) -> (Booted, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "hr-voice-checkpoint-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut config = doc(
        Some(voice_on()),
        admission(2, 6, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    );
    config["archive"] = json!({"mode": "durable", "path": dir.join("archive.sqlite")});
    config["checkpoint"] = json!({"mode": "durable", "path": dir.join("state.json")});
    let booted = boot_doc(config);
    std::fs::create_dir(dir.join("state.checkpoint.tmp")).unwrap();
    (booted, dir)
}

#[cfg(feature = "sqlite")]
#[test]
fn pending_stop_precedes_a_failing_step_barrier() {
    let (mut booted, dir) = blocked_checkpoint("entry");
    booted.host.voice_control_handle().request_stop();
    booted.host.step(NOW + 1);
    assert!(booted.host.checkpoint_failed(), "the barrier still runs");
    assert_eq!(booted.host.estop_reason(), Some("voice_stop"));
    assert_eq!(wait_device_estop(&booted.device), vec!["voice_stop"]);
    assert!(booted.device.acts().is_empty());
    drop(booted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "sqlite")]
#[test]
fn failed_model_write_ahead_releases_the_unsent_voice_turn() {
    let (mut booted, dir) = blocked_checkpoint("model");
    let gate = VoiceGate::local();
    let indication = gate.query(1, 1, "query", None, NOW).unwrap();
    let _ = booted.host.voice_indication(indication, NOW);
    assert!(booted.host.checkpoint_failed());
    assert!(booted.host.is_estopped());
    assert_eq!(booted.transport.len(), 0);
    assert!(booted.host.rounds().is_empty());
    let state = booted.host.kernel().state(booted.handles[0]).unwrap();
    assert_eq!(state.inflight(), 0, "unsent model request leaked an admission");
    drop(booted);
    std::fs::remove_dir_all(dir).unwrap();
}

// ---------------------------------------------------------------------------
// Phase142: trusted-local explicit-final utterance closure
// ---------------------------------------------------------------------------

fn other_events(host: &Host, name: &str) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    events(host).into_iter().filter(|event| event.kind == EventKind::Other(name.to_owned())).collect()
}

#[test]
fn voice_final_closes_pending_utterance_and_late_revisions_are_typed_rejected_without_mutation() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let first = booted.host.voice_indication(gate.query(1, 1, "first query", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.transport.len(), 1);
    let partial = booted.host.voice_indication(gate.query(2, 2, "early partial", Some(0.2), NOW + 1_000).unwrap(), NOW + 1_000);
    assert_eq!(partial.kind, VoiceAckKind::Queued);
    assert_eq!(partial.reason.as_deref(), Some("voice_slots"));
    assert_eq!(partial.queue_len, 1);
    assert_eq!(booted.transport.len(), 1);

    let final_text = "final pending text";
    let final_ack = booted.host.voice_indication(gate.query_final(3, 2, final_text, Some(0.9), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(final_ack.kind, VoiceAckKind::Finalized, "{final_ack:?}");
    assert_eq!(final_ack.seq, 3);
    assert_eq!(final_ack.utterance_id, 2);
    assert_eq!(final_ack.reason, None);
    assert_eq!(final_ack.round, None, "final revision of a pending utterance is not a second accepted round");
    assert_eq!(final_ack.queue_len, 1);
    assert_eq!(final_ack.text_bytes, Some(final_text.len()));
    assert_eq!(final_ack.original_bytes, Some(final_text.len()));
    assert!(!final_ack.truncated);
    assert_eq!(booted.transport.len(), 1, "closing pending utterance starts no request");
    let finalized = other_events(&booted.host, "voice.query.finalized");
    assert_eq!(finalized.len(), 1, "one transcript-free closure observation");
    assert_eq!(finalized[0].data["seq"], 3);
    assert_eq!(finalized[0].data["utterance_id"], 2);
    assert_eq!(finalized[0].data["ack_kind"], "finalized");
    assert_eq!(finalized[0].data["bytes"], final_text.len());
    assert_eq!(finalized[0].data["original_bytes"], final_text.len());
    assert_eq!(finalized[0].data["truncated"], false);
    assert_eq!(finalized[0].data["queue_len"], 1);
    assert!(other_events(&booted.host, "voice.query.updated").is_empty(), "final closure is not the ordinary non-final Updated event");

    let late = booted.host.voice_indication(gate.query(4, 2, "late non-final must never apply", Some(0.1), NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(late.kind, VoiceAckKind::Rejected, "{late:?}");
    assert_eq!(late.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(late.seq, 4);
    assert_eq!(late.utterance_id, 2);
    assert_eq!(booted.transport.len(), 1);
    let late_final = booted.host.voice_indication(gate.query_final(5, 2, "late final must never apply", Some(0.05), NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(late_final.kind, VoiceAckKind::Rejected, "{late_final:?}");
    assert_eq!(late_final.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(late_final.seq, 5);
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1);
    assert!(other_events(&booted.host, "voice.query.updated").is_empty());
    let rejected = other_events(&booted.host, "voice.rejected");
    assert_eq!(rejected.iter().filter(|event| event.data["utterance_id"] == 2 && event.data["reason"] == "utterance_finalized").count(), 2, "both late revisions are observable typed rejections");

    booted.transport.complete(0);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 2 || host.is_estopped());
    assert_eq!(booted.transport.len(), 2);
    let payload = booted.transport.payload(1);
    assert_eq!(payload["voice_query"]["utterance_id"], 2);
    assert_eq!(payload["voice_query"]["text"], final_text);
    assert_eq!(payload["voice_query"]["confidence"], 0.9);
    assert_eq!(payload["voice_query"]["seq"], 3);
    assert_eq!(payload["voice_query"]["at_us"], NOW + 2_000);
    assert_eq!(payload["voice_query"]["original_bytes"], final_text.len());
    assert_eq!(payload["voice_query"]["truncated"], false);

    let late_after_dispatch = booted.host.voice_indication(gate.query(6, 2, "late after dispatch", None, now).unwrap(), now);
    assert_eq!(late_after_dispatch.kind, VoiceAckKind::Rejected);
    assert_eq!(late_after_dispatch.reason.as_deref(), Some("utterance_finalized"));
    let late_final_after_dispatch = booted.host.voice_indication(gate.query_final(7, 2, "late final after dispatch", None, now).unwrap(), now);
    assert_eq!(late_final_after_dispatch.kind, VoiceAckKind::Rejected);
    assert_eq!(late_final_after_dispatch.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 2, "closed utterance never revives or sends a late revision");
    assert_eq!(other_events(&booted.host, "voice.query.duplicate").len(), 0);
    booted.host.shutdown();
}

#[test]
fn voice_final_new_utterances_record_closure_for_accepted_and_queued_outcomes() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let accepted = booted.host.voice_indication(gate.query_final(1, 11, "final immediate", Some(0.7), NOW).unwrap(), NOW);
    assert_eq!(accepted.kind, VoiceAckKind::Accepted, "{accepted:?}");
    assert!(accepted.round.is_some());
    assert_eq!(accepted.seq, 1);
    assert_eq!(accepted.utterance_id, 11);
    assert_eq!(accepted.text_bytes, Some("final immediate".len()));
    assert_eq!(accepted.original_bytes, Some("final immediate".len()));
    assert!(!accepted.truncated);
    assert_eq!(booted.transport.len(), 1);
    let accepted_events = other_events(&booted.host, "voice.query.finalized");
    assert_eq!(accepted_events.len(), 1);
    assert_eq!(accepted_events[0].data["ack_kind"], "accepted");
    assert_eq!(accepted_events[0].data["utterance_id"], 11);
    assert_eq!(accepted_events[0].data["seq"], 1);
    let late_accepted = booted.host.voice_indication(gate.query(2, 11, "late after accepted final", Some(0.2), NOW + 1_000).unwrap(), NOW + 1_000);
    assert_eq!(late_accepted.kind, VoiceAckKind::Rejected);
    assert_eq!(late_accepted.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 1);

    let queued = booted.host.voice_indication(gate.query_final(3, 12, "final queued", Some(0.6), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(queued.kind, VoiceAckKind::Queued, "{queued:?}");
    assert_eq!(queued.reason.as_deref(), Some("voice_slots"));
    assert_eq!(queued.queue_len, 1);
    assert_eq!(queued.text_bytes, Some("final queued".len()));
    assert_eq!(queued.original_bytes, Some("final queued".len()));
    assert_eq!(booted.transport.len(), 1);
    let queued_events = other_events(&booted.host, "voice.query.finalized");
    assert_eq!(queued_events.len(), 2);
    assert_eq!(queued_events[1].data["ack_kind"], "queued");
    assert_eq!(queued_events[1].data["utterance_id"], 12);
    assert_eq!(queued_events[1].data["seq"], 3);
    let late_queued = booted.host.voice_indication(gate.query_final(4, 12, "late final must never apply", Some(0.1), NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(late_queued.kind, VoiceAckKind::Rejected);
    assert_eq!(late_queued.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 1);

    booted.transport.complete(0);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 2 || host.is_estopped());
    assert_eq!(booted.transport.len(), 2);
    let payload = booted.transport.payload(1);
    assert_eq!(payload["voice_query"]["utterance_id"], 12);
    assert_eq!(payload["voice_query"]["text"], "final queued");
    assert_eq!(payload["voice_query"]["confidence"], 0.6);
    assert_eq!(payload["voice_query"]["seq"], 3);
    assert_eq!(payload["voice_query"]["at_us"], NOW + 2_000);
    let late_after_start = booted.host.voice_indication(gate.query(5, 12, "late after queued final started", None, now).unwrap(), now);
    assert_eq!(late_after_start.kind, VoiceAckKind::Rejected);
    assert_eq!(late_after_start.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 2);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 2, "no duplicate closure event from a rejected late revision");
    booted.host.shutdown();
}

#[test]
fn voice_final_on_dispatched_or_redirected_known_id_stays_ordinary_duplicate_without_retroactive_closure() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let first = booted.host.voice_indication(gate.query(1, 21, "non-final immediate", Some(0.7), NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.transport.len(), 1);
    let final_after_dispatch = booted.host.voice_indication(gate.query_final(2, 21, "final after dispatch", Some(0.2), NOW + 1_000).unwrap(), NOW + 1_000);
    assert_eq!(final_after_dispatch.kind, VoiceAckKind::Duplicate, "{final_after_dispatch:?}");
    assert_eq!(final_after_dispatch.reason, None);
    assert_eq!(final_after_dispatch.seq, 2);
    assert_eq!(final_after_dispatch.utterance_id, 21);
    assert_eq!(booted.transport.len(), 1);
    let normal_late = booted.host.voice_indication(gate.query(3, 21, "ordinary late duplicate", None, NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(normal_late.kind, VoiceAckKind::Duplicate, "no retroactive utterance_finalized state");
    assert_eq!(normal_late.reason, None);
    assert_eq!(booted.transport.len(), 1);
    assert!(other_events(&booted.host, "voice.query.finalized").is_empty(), "final on already-dispatched id never closes it");
    let pending = booted.host.voice_indication(gate.query(4, 22, "pending before redirect", None, NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(pending.kind, VoiceAckKind::Queued);
    let redirect = booted.host.voice_indication(gate.redirect(5, 23, &[22], NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(redirect.kind, VoiceAckKind::Redirected);
    assert_eq!(redirect.superseded, vec![22]);
    assert_eq!(booted.transport.len(), 1);
    let final_after_redirect = booted.host.voice_indication(gate.query_final(6, 22, "final after redirect", Some(0.4), NOW + 5_000).unwrap(), NOW + 5_000);
    assert_eq!(final_after_redirect.kind, VoiceAckKind::Duplicate, "{final_after_redirect:?}");
    assert_eq!(final_after_redirect.reason, None);
    assert_eq!(booted.transport.len(), 1);
    let normal_after_redirect = booted.host.voice_indication(gate.query(7, 22, "normal after redirect", None, NOW + 6_000).unwrap(), NOW + 6_000);
    assert_eq!(normal_after_redirect.kind, VoiceAckKind::Duplicate, "Redirected id was not retroactively finalized");
    assert_eq!(normal_after_redirect.reason, None);
    assert_eq!(booted.transport.len(), 1);
    assert!(other_events(&booted.host, "voice.query.finalized").is_empty(), "neither final nor normal late query finalized a known nonpending id");
    booted.host.shutdown();
}

#[test]
fn voice_final_new_rejected_by_queue_full_or_no_fire_never_marks_closure() {
    let gate = VoiceGate::local();
    // queue_full path: a new final rejected by bounded max_pending must not close.
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let first = booted.host.voice_indication(gate.query(1, 1, "occupy slot", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(booted.host.voice_indication(gate.query(2, 2, "queued one", None, NOW + 1_000).unwrap(), NOW + 1_000).kind, VoiceAckKind::Queued);
    assert_eq!(booted.host.voice_indication(gate.query(3, 3, "queued two", None, NOW + 2_000).unwrap(), NOW + 2_000).kind, VoiceAckKind::Queued);
    let rejected = booted.host.voice_indication(gate.query_final(4, 4, "final rejected by queue full", Some(0.8), NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(rejected.kind, VoiceAckKind::Rejected, "{rejected:?}");
    assert_eq!(rejected.reason.as_deref(), Some("queue_full"));
    assert_eq!(rejected.utterance_id, 4);
    assert_eq!(booted.transport.len(), 1);
    assert!(other_events(&booted.host, "voice.query.finalized").is_empty(), "rejected new final must not emit closure");
    let rejected_events = other_events(&booted.host, "voice.rejected");
    assert_eq!(rejected_events.iter().filter(|event| event.data["utterance_id"] == 4 && event.data["reason"] == "queue_full").count(), 1);
    // Still full: retrying id4 is queue_full again, never utterance_finalized.
    let retry_full = booted.host.voice_indication(gate.query(5, 4, "retry while queue full", None, NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(retry_full.kind, VoiceAckKind::Rejected);
    assert_eq!(retry_full.reason.as_deref(), Some("queue_full"), "rejected final did not poison the id as finalized");
    assert_eq!(booted.transport.len(), 1);
    // After one pending slot is admitted, id4 can be queued normally as a new id.
    booted.transport.complete(0);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 2 || host.is_estopped());
    assert_eq!(booted.transport.len(), 2);
    let retry = booted.host.voice_indication(gate.query(6, 4, "retry after release", None, now).unwrap(), now);
    assert_eq!(retry.kind, VoiceAckKind::Queued, "{retry:?}");
    assert_eq!(retry.queue_len, 2);
    assert_eq!(retry.reason.as_deref(), Some("voice_slots"), "inherited reason of the pending front refusal");
    assert!(!matches!(retry.kind, VoiceAckKind::Rejected), "retry is not utterance_finalized");
    assert!(other_events(&booted.host, "voice.query.finalized").is_empty());
    assert_eq!(booted.transport.len(), 2);
    let final_after_retry = booted.host.voice_indication(gate.query_final(7, 4, "now legitimately final", Some(0.9), now).unwrap(), now);
    assert_eq!(final_after_retry.kind, VoiceAckKind::Finalized, "{final_after_retry:?}");
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1, "the later legitimate final is the first closure");
    let late = booted.host.voice_indication(gate.query(8, 4, "late after legitimate final", None, now).unwrap(), now);
    assert_eq!(late.kind, VoiceAckKind::Rejected);
    assert_eq!(late.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 2);
    booted.host.shutdown();

    // no_fire path: keep the voice owner live with an in-flight accepted round,
    // then revoke FIRE through the kernel's monotonic permission API. While the
    // round is still active the owner remains resolvable, so Host's explicit
    // no_fire check rejects the pending of a new final. The Rejected ack must not
    // mark finalization; the known id remains ordinary Duplicate.
    let mut nofire = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let live_ack = nofire.host.voice_indication(gate.query(1, 41, "hold owner live with active round", None, NOW).unwrap(), NOW);
    assert_eq!(live_ack.kind, VoiceAckKind::Accepted, "{live_ack:?}");
    assert_eq!(nofire.transport.len(), 1);
    let owner_handle = nofire.handles[0];
    let revoked = nofire.host.kernel_mut().revoke(None, owner_handle, Rights::FIRE, |_, _, _| true);
    assert!(revoked, "FIRE is revocable while the owner has an active round");
    let ack = nofire.host.voice_indication(gate.query_final(2, 42, "final without fire must not close", Some(0.8), NOW).unwrap(), NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected, "{ack:?}");
    assert_eq!(ack.reason.as_deref(), Some("no_fire"));
    assert_eq!(nofire.transport.len(), 1, "only the earlier live owner round request exists; the rejected new final emits none");
    assert!(other_events(&nofire.host, "voice.query.finalized").is_empty(), "rejected no_fire final is not finalized");
    let after_nf = nofire.host.voice_indication(gate.query(3, 42, "known after rejected final", None, NOW + 1_000).unwrap(), NOW + 1_000);
    assert_eq!(after_nf.kind, VoiceAckKind::Duplicate, "not utterance_finalized: {after_nf:?}");
    assert_eq!(after_nf.reason, None);
    let after_nf_final = nofire.host.voice_indication(gate.query_final(4, 42, "final after rejected final", None, NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(after_nf_final.kind, VoiceAckKind::Duplicate, "known non-pending final is ordinary Duplicate, not closure: {after_nf_final:?}");
    assert_eq!(after_nf_final.reason, None);
    assert!(other_events(&nofire.host, "voice.query.finalized").is_empty());
    assert_eq!(nofire.transport.len(), 1, "late Duplicate attempts emit no requests");
    nofire.host.shutdown();
}

#[test]
fn voice_stop_retains_finalized_state_and_late_queries_remain_rejected() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let first = booted.host.voice_indication(gate.query(1, 51, "occupy voice slot", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.host.voice_indication(gate.query(2, 52, "pending to finalize", None, NOW + 1_000).unwrap(), NOW + 1_000).kind, VoiceAckKind::Queued);
    let closed = booted.host.voice_indication(gate.query_final(3, 52, "closed before stop", Some(0.85), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(closed.kind, VoiceAckKind::Finalized, "{closed:?}");
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1);
    assert_eq!(booted.transport.len(), 1);
    let stop = booted.host.voice_indication(gate.stop(4, 53, None, NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(final_query_progress(&closed, &events(&booted.host)), Some(FinalQueryProgress::Stopped));
    assert_eq!(stop.kind, VoiceAckKind::Stopped, "{stop:?}");
    assert_eq!(stop.reason.as_deref(), Some("voice_stop"));
    assert!(booted.host.is_estopped());
    assert_eq!(booted.host.estop_reason(), Some("voice_stop"));
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1, "Stop does not erase the closure observation");
    // Stop's existing estopped precedence remains: late queries cannot reach or revive
    // the closed utterance; the retained finalized state is asserted at VoiceState level.
    let late = booted.host.voice_indication(gate.query(5, 52, "late after stop must not revive", None, NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(late.kind, VoiceAckKind::Rejected, "{late:?}");
    assert_eq!(late.reason.as_deref(), Some("estopped"), "existing Stop precedence is preserved");
    let late_final = booted.host.voice_indication(gate.query_final(6, 52, "late final after stop", None, NOW + 5_000).unwrap(), NOW + 5_000);
    assert_eq!(late_final.kind, VoiceAckKind::Rejected);
    assert_eq!(late_final.reason.as_deref(), Some("estopped"));
    let new_after_stop = booted.host.voice_indication(gate.query(7, 54, "new speech after stop", None, NOW + 6_000).unwrap(), NOW + 6_000);
    assert_eq!(new_after_stop.kind, VoiceAckKind::Rejected);
    assert_eq!(new_after_stop.reason.as_deref(), Some("estopped"));
    assert_eq!(booted.transport.len(), 1, "stop/late queries produce no new request");
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1, "late rejected queries do not emit closure");
    booted.host.shutdown();
}

#[test]
fn voice_redirect_of_finalized_pending_utterance_keeps_finalized_late_rejection() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    assert_eq!(booted.host.voice_indication(gate.query(1, 61, "occupy voice slot", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    assert_eq!(booted.host.voice_indication(gate.query(2, 62, "pending to finalize", None, NOW + 1_000).unwrap(), NOW + 1_000).kind, VoiceAckKind::Queued);
    let closed = booted.host.voice_indication(gate.query_final(3, 62, "final before redirect", Some(0.8), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(closed.kind, VoiceAckKind::Finalized, "{closed:?}");
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1);
    let redirect = booted.host.voice_indication(gate.redirect(4, 63, &[62], NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(redirect.kind, VoiceAckKind::Redirected, "{redirect:?}");
    assert_eq!(redirect.superseded, vec![62]);
    assert_eq!(final_query_progress(&closed, &events(&booted.host)), Some(FinalQueryProgress::Withdrawn));
    assert!(redirect.ignored.is_empty());
    assert_eq!(booted.transport.len(), 1);
    let late = booted.host.voice_indication(gate.query(5, 62, "late after final redirect", None, NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(late.kind, VoiceAckKind::Rejected, "finalized state survives Redirect: {late:?}");
    assert_eq!(late.reason.as_deref(), Some("utterance_finalized"));
    let late_final = booted.host.voice_indication(gate.query_final(6, 62, "late final after final redirect", None, NOW + 5_000).unwrap(), NOW + 5_000);
    assert_eq!(late_final.kind, VoiceAckKind::Rejected);
    assert_eq!(late_final.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1, "redirect/late rejection emit no closure");
    booted.host.shutdown();
}

// Two pending slots give a 32-entry history. A long response can outlive
// the history when a producer revises its plans many times.
fn turn_over_voice_history(host: &mut Host, now: u64) {
    let gate = VoiceGate::local();
    for n in 0..34 {
        let seq = 4 + 2 * n;
        let id = 100 + n;
        let next = gate.query(seq, id, "tentative", None, now).unwrap();
        assert_eq!(host.voice_indication(next, now).kind, VoiceAckKind::Queued);
        let drop_it = gate.redirect(seq + 1, 500 + n, &[id], now).unwrap();
        assert_eq!(host.voice_indication(drop_it, now).superseded, [id]);
    }
}

#[test]
fn final_query_can_abort_during_dispatch_before_the_ack_exists() {
    // A required staged audio block is absent at assembly time.
    let mut t = voice_trigger(json!({"rpm_class":"voice"}), ALL_RIGHTS, "reactor");
    t["input"]["blocks"] = json!([{
        "kind":"audio", "source":"program:18446744073709551615.capture", "max_age_ms":20,
        "params":{"min_media_items":1}
    }]);
    let mut b = boot_doc(doc(Some(voice_on()), admission(10, 20, 1, 1), vec![t]));
    let host = &mut b.host;
    let query = VoiceGate::local().query_final(1, 10, "final", None, NOW).unwrap();
    let ack = host.voice_indication(query, NOW);
    assert_eq!(ack.kind, VoiceAckKind::Accepted, "{ack:?}");
    assert_eq!(b.transport.len(), 0);
    let round = ack.round.unwrap();
    let history = events(host);
    let abort = history.iter().position(|e| e.kind == EventKind::RoundAborted && e.round == Some(round)).unwrap();
    let start = history.iter().position(|e| e.kind.as_str() == "voice.query" && e.round == Some(round)).unwrap();
    assert!(abort < start);
    assert_eq!(final_query_progress(&ack, &history), Some(FinalQueryProgress::Aborted(round)));
    assert_eq!(final_query_progress(&ack, &history[start..]), None, "early abort was evicted");
    host.shutdown();
}

#[test]
fn observe_only_the_acknowledged_final_even_when_an_old_round_reused_the_id() {
    use FinalQueryProgress::*;
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(json!({"enabled":true, "max_pending":2})),
        admission(50, 100, 1, 1),
        vec![voice_trigger(json!({"rpm_class":"voice"}), ALL_RIGHTS, "reactor")],
    ));
    let mut now = NOW;
    let old = b.host.voice_indication(gate.query_final(1, 10, "old", None, now).unwrap(), now);
    let first = old.round.unwrap();
    assert_eq!(final_query_progress(&old, &events(&b.host)), Some(Started(first)));
    turn_over_voice_history(&mut b.host, now);
    let redirect = gate.redirect(80, 900, &[10], now).unwrap();
    assert_eq!(b.host.voice_indication(redirect, now).superseded, [10]);
    assert_eq!(final_query_progress(&old, &events(&b.host)), Some(Aborted(first)));

    let busy = gate.query(81, 901, "busy", None, now).unwrap();
    assert_eq!(b.host.voice_indication(busy, now).kind, VoiceAckKind::Accepted);
    let latest = gate.query_final(82, 10, "replacement", None, now).unwrap();
    let ack = b.host.voice_indication(latest.clone(), now);
    assert_eq!(ack.kind, VoiceAckKind::Queued);
    let replay = b.host.voice_indication(latest, now);
    assert_eq!(replay.reason.as_deref(), Some("sequence_replay"));
    assert_eq!(final_query_progress(&replay, &events(&b.host)), None);
    assert_eq!(final_query_progress(&ack, &events(&b.host)), Some(Finalized));

    b.transport.complete(1);
    pump_until(&mut b.host, &mut now, |_| b.transport.len() == 3);
    let Some(Started(second)) = final_query_progress(&ack, &events(&b.host)) else {
        panic!("missing second dispatch");
    };
    assert_ne!(second, first);
    b.transport.complete(2);
    pump_until(&mut b.host, &mut now, |host| !round_events(host, EventKind::RoundCommitted, second).is_empty());
    let mut history = events(&b.host);
    assert_eq!(final_query_progress(&ack, &history), Some(Committed(second)));
    assert_eq!(final_query_progress(&old, &history), Some(Aborted(first)));
    let start = history.iter().position(|e| e.kind == EventKind::RoundStarted && e.round == Some(second)).unwrap();
    assert_eq!(final_query_progress(&ack, &history[start..]), None, "closure evicted");
    history.remove(start);
    assert_eq!(final_query_progress(&ack, &history), None, "missing evidence inside snapshot");
    b.host.shutdown();
}

#[test]
fn history_turnover_cannot_shadow_a_live_voice_round_or_steal_its_redirect() {
    for (new_final, queued_final) in [(false, false), (true, false), (false, true)] {
        let gate = VoiceGate::local();
        let mut b = boot_doc(doc(
            Some(json!({"enabled":true, "max_pending":2})),
            admission(50, 100, 1, 1),
            vec![voice_trigger(json!({"rpm_class":"voice"}), ALL_RIGHTS, "reactor")],
        ));
        let mut now = NOW;
        if queued_final {
            let busy = gate.query(1, 9, "busy", None, now).unwrap();
            assert_eq!(b.host.voice_indication(busy, now).kind, VoiceAckKind::Accepted);
        }
        let first = if new_final {
            gate.query_final(2, 10, "initial", None, now)
        } else {
            gate.query(2, 10, "initial", None, now)
        }.unwrap();
        let ack = b.host.voice_indication(first, now);
        if queued_final {
            assert_eq!(ack.kind, VoiceAckKind::Queued);
            let last = gate.query_final(3, 10, "final revision", None, now).unwrap();
            assert_eq!(b.host.voice_indication(last, now).kind, VoiceAckKind::Finalized);
            b.transport.complete(0);
            pump_until(&mut b.host, &mut now, |_| b.transport.len() == 2);
        } else {
            assert_eq!(ack.kind, VoiceAckKind::Accepted);
        }
        let index = b.transport.len() - 1;
        assert_eq!(b.transport.payload(index)["voice_query"]["utterance_id"], 10);
        turn_over_voice_history(&mut b.host, now);
        for late in [
            gate.query(80, 10, "late", None, now).unwrap(),
            gate.query_final(81, 10, "late final", None, now).unwrap(),
        ] {
            let reply = b.host.voice_indication(late, now);
            if new_final || queued_final {
                assert_eq!(reply.kind, VoiceAckKind::Rejected);
                assert_eq!(reply.reason.as_deref(), Some("utterance_finalized"));
            } else {
                assert_eq!(reply.kind, VoiceAckKind::Duplicate);
            }
        }
        assert!(!b.transport.is_cancelled(index));
        let redirect = gate.redirect(82, 900, &[10], now).unwrap();
        assert_eq!(b.host.voice_indication(redirect, now).superseded, [10]);
        assert!(b.transport.is_cancelled(index), "redirect must reach the original round");
        pump_quiet(&mut b.host, &mut now);
        assert_eq!(b.transport.len(), index + 1);
        assert_eq!(other_events(&b.host, "voice.query.finalized").len(),
                   usize::from(new_final || queued_final));
        // The evicted id becomes reusable as soon as the original round is gone.
        let reuse = gate.query(83, 10, "fresh", None, now).unwrap();
        assert_eq!(b.host.voice_indication(reuse, now).kind, VoiceAckKind::Accepted);
        assert_eq!(b.transport.len(), index + 2);
        assert!(!b.transport.is_cancelled(index + 1));
        b.host.shutdown();
    }
}

#[test]
fn redirect_retains_the_id_until_the_held_action_settles() {
    let mut b = boot_doc(doc(
        Some(json!({"enabled":true, "max_pending":2})),
        admission(50, 100, 1, 1),
        vec![voice_trigger(json!({"rpm_class":"voice"}), ALL_RIGHTS, "reactor")],
    ));
    b.device.hold_acts(true);
    let gate = VoiceGate::local();
    let first = gate.query_final(1, 10, "initial", None, NOW).unwrap();
    let original = b.host.voice_indication(first, NOW);
    let round = original.round.unwrap();
    b.transport.function_call(0, "c1", "click", r#"{"x":10,"y":20}"#);
    b.transport.complete(0);
    let mut now = NOW + 1_000;
    pump_until(&mut b.host, &mut now, |_| b.device.held() > 0);
    turn_over_voice_history(&mut b.host, now);
    let redirect = gate.redirect(80, 900, &[10], now).unwrap();
    assert_eq!(b.host.voice_indication(redirect, now).superseded, [10]);
    assert!(round_events(&b.host, EventKind::RoundAborted, round).is_empty());
    // No intervening step. The device response has not been settled yet.
    assert_eq!(final_query_progress(&original, &events(&b.host)), Some(FinalQueryProgress::Started(round)));
    let repeated = gate.redirect(81, 901, &[10], now).unwrap();
    assert_eq!(b.host.voice_indication(repeated, now).ignored, [10]);
    let late = gate.query(82, 10, "late", None, now).unwrap();
    let ack = b.host.voice_indication(late, now);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("utterance_finalized"));
    pump_until(&mut b.host, &mut now, |host| {
        round_events(host, EventKind::RoundAborted, round).len() == 1
    });
    assert_eq!(final_query_progress(&original, &events(&b.host)), Some(FinalQueryProgress::Aborted(round)));
    assert_eq!(b.device.acts().len(), 1);
    assert_eq!(b.transport.len(), 1);
    let reuse = gate.query(83, 10, "fresh", None, now).unwrap();
    assert_eq!(b.host.voice_indication(reuse, now).kind, VoiceAckKind::Accepted);
    b.host.shutdown();
}

#[test]
fn voice_final_host_known_history_eviction_boundary_changes_late_rejection_at_exact_limit() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(50, 100, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    let mut seq = 1u64;
    let mut now = NOW;
    let seed = booted.host.voice_indication(gate.query_final(seq, 10, "final seed", Some(0.8), now).unwrap(), now); seq += 1;
    assert_eq!(seed.kind, VoiceAckKind::Accepted);
    assert_eq!(booted.transport.len(), 1);
    booted.transport.complete(0);
    now += 100_000;
    pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    let before = booted.host.voice_indication(gate.query(seq, 10, "late before eviction", None, now).unwrap(), now); seq += 1;
    assert_eq!(before.kind, VoiceAckKind::Rejected);
    assert_eq!(before.reason.as_deref(), Some("utterance_finalized"));
    // max_pending=2 => known_limit=max(32,16)=32. Seed id10 + 31 fillers = 32 known:
    // the finalized id is not yet evicted; fillers are accepted and drained one by one.
    for n in 0..31u64 {
        let id = 100 + n;
        let ack = booted.host.voice_indication(gate.query(seq, id, "known filler", None, now).unwrap(), now); seq += 1;
        assert_eq!(ack.kind, VoiceAckKind::Accepted, "filler {id} at {n}: {ack:?}");
        let index = booted.transport.len() - 1;
        booted.transport.complete(index);
        now += 100_000;
        pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    }
    assert_eq!(booted.transport.len(), 32, "seed + 31 fillers");
    let at_limit = booted.host.voice_indication(gate.query(seq, 10, "late at known boundary before eviction", None, now).unwrap(), now); seq += 1;
    assert_eq!(at_limit.kind, VoiceAckKind::Rejected, "at exactly known_limit=32 id10 is still finalized: {at_limit:?}");
    assert_eq!(at_limit.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 32);
    // The 32nd new known id makes known=33 > 32: oldest non-pending id10 is evicted
    // with its finalized flag together, so reuse is new again and not utterance_finalized.
    let evictor = booted.host.voice_indication(gate.query(seq, 131, "evicting filler", None, now).unwrap(), now); seq += 1;
    assert_eq!(evictor.kind, VoiceAckKind::Accepted, "{evictor:?}");
    assert_eq!(booted.transport.len(), 33);
    booted.transport.complete(32);
    now += 100_000;
    pump_until(&mut booted.host, &mut now, |host| host.rounds().is_empty() && host.llm_rounds().is_empty());
    let reused = booted.host.voice_indication(gate.query(seq, 10, "reused after eviction", None, now).unwrap(), now); seq += 1;
    assert_eq!(reused.kind, VoiceAckKind::Accepted, "evicted id10 is a new normal utterance: {reused:?}");
    assert_ne!(reused.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 34);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1, "eviction/reuse does not create retroactive closure events");
    booted.host.shutdown();
}

#[test]
fn voice_final_late_seq_is_consumed_globally_and_equal_seq_replay_wins_over_finalized() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    assert_eq!(booted.host.voice_indication(gate.query(1, 71, "occupy voice slot", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    assert_eq!(booted.host.voice_indication(gate.query(2, 72, "pending early", None, NOW + 1_000).unwrap(), NOW + 1_000).kind, VoiceAckKind::Queued);
    let closed = booted.host.voice_indication(gate.query_final(3, 72, "closed pending seq3", Some(0.8), NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(closed.kind, VoiceAckKind::Finalized, "{closed:?}");
    assert_eq!(booted.transport.len(), 1);
    // Equal seq replay is rejected by check_sequence before the finalized-state check.
    let equal_replay = booted.host.voice_indication(gate.query(3, 72, "equal seq replay after final", None, NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(equal_replay.kind, VoiceAckKind::Rejected, "{equal_replay:?}");
    assert_eq!(equal_replay.reason.as_deref(), Some("sequence_replay"));
    assert_eq!(booted.transport.len(), 1);
    // A newer late revision is finalized-rejected but still advances global last_seq to 4.
    let late4 = booted.host.voice_indication(gate.query(4, 72, "late seq4 must be consumed", None, NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(late4.kind, VoiceAckKind::Rejected);
    assert_eq!(late4.reason.as_deref(), Some("utterance_finalized"));
    let reuse4 = booted.host.voice_indication(gate.query(4, 73, "reuse consumed seq4 on new id", None, NOW + 5_000).unwrap(), NOW + 5_000);
    assert_eq!(reuse4.kind, VoiceAckKind::Rejected, "global seq4 was consumed by the rejected late revision: {reuse4:?}");
    assert_eq!(reuse4.reason.as_deref(), Some("sequence_replay"));
    let next5 = booted.host.voice_indication(gate.query(5, 73, "valid seq5 after advancement", None, NOW + 6_000).unwrap(), NOW + 6_000);
    assert_eq!(next5.kind, VoiceAckKind::Queued, "seq5 advances beyond the rejected seq4: {next5:?}");
    assert_eq!(next5.queue_len, 2);
    assert_eq!(booted.transport.len(), 1);
    // The final revision's stored seq stayed 3 despite equal replay/seq4 late rev.
    booted.transport.complete(0);
    let mut now = NOW + 100_000;
    pump_until(&mut booted.host, &mut now, |host| booted.transport.len() >= 2 || host.is_estopped());
    assert_eq!(booted.transport.len(), 2);
    let payload = booted.transport.payload(1);
    assert_eq!(payload["voice_query"]["utterance_id"], 72);
    assert_eq!(payload["voice_query"]["text"], "closed pending seq3");
    assert_eq!(payload["voice_query"]["confidence"], 0.8);
    assert_eq!(payload["voice_query"]["seq"], 3);
    assert_eq!(payload["voice_query"]["at_us"], NOW + 2_000);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1);
    booted.host.shutdown();
}

#[test]
fn voice_queued_behind_pending_ack_zero_bounds_is_inherited_and_final_closure_event_reports_real_bounds() {
    let mut booted = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 3, "max_utterance_bytes": 16})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let gate = VoiceGate::local();
    assert_eq!(booted.host.voice_indication(gate.query(1, 81, "first", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let front_text = "front pending";
    let front = booted.host.voice_indication(gate.query(2, 82, front_text, None, NOW + 1_000).unwrap(), NOW + 1_000);
    assert_eq!(front.kind, VoiceAckKind::Queued);
    assert_eq!(front.text_bytes, Some(front_text.len()), "the front pending id gets its real bounds");
    assert_eq!(front.original_bytes, Some(front_text.len()));
    assert!(!front.truncated);
    // Preexisting main811 quirk: `bytes` is computed from `front_pending().filter(id==utid)`,
    // so a new id queued behind another pending utterance reports Some(0)/Some(0)/false
    // even though its own pending text is long/truncated. This is inherited behavior,
    // pinned here rather than silently changing the frozen ack contract.
    let behind_text = "queued behind text much too long";
    let (expected_behind, original_behind, truncated_behind) = truncate_utterance(behind_text, 16);
    assert!(truncated_behind && !expected_behind.is_empty());
    let behind = booted.host.voice_indication(gate.query(3, 83, behind_text, None, NOW + 2_000).unwrap(), NOW + 2_000);
    assert_eq!(behind.kind, VoiceAckKind::Queued, "{behind:?}");
    assert_eq!(behind.queue_len, 2);
    assert_eq!(behind.text_bytes, Some(0), "inherited queued-behind pending zero text_bytes quirk");
    assert_eq!(behind.original_bytes, Some(0), "inherited queued-behind pending zero original_bytes quirk");
    assert!(!behind.truncated, "inherited queued-behind pending false truncated quirk");
    let queued83 = other_events(&booted.host, "voice.queued").into_iter().find(|event| event.data["utterance_id"] == 83).expect("voice.queued for id83");
    assert_eq!(queued83.data["bytes"], 0);
    assert_eq!(queued83.data["original_bytes"], 0);
    assert_eq!(queued83.data["truncated"], false);
    assert_eq!(original_behind, behind_text.len());
    let final_text = "final queued behind pending long";
    let (expected_final, original_final, truncated_final) = truncate_utterance(final_text, 16);
    assert!(truncated_final && !expected_final.is_empty());
    let final_ack = booted.host.voice_indication(gate.query_final(4, 84, final_text, Some(0.7), NOW + 3_000).unwrap(), NOW + 3_000);
    assert_eq!(final_ack.kind, VoiceAckKind::Queued, "new final queued behind pending keeps ordinary Queued kind: {final_ack:?}");
    assert_eq!(final_ack.reason.as_deref(), Some("voice_slots"));
    assert_eq!(final_ack.queue_len, 3);
    assert_eq!(final_ack.text_bytes, Some(0), "frozen ack quirk preserved for new final queued behind pending");
    assert_eq!(final_ack.original_bytes, Some(0));
    assert!(!final_ack.truncated);
    assert_eq!(booted.transport.len(), 1);
    let finalized = other_events(&booted.host, "voice.query.finalized");
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].data["ack_kind"], "queued");
    assert_eq!(finalized[0].data["seq"], 4);
    assert_eq!(finalized[0].data["utterance_id"], 84);
    assert_eq!(finalized[0].data["bytes"], expected_final.len(), "closure event uses the pending utterance's real bounded bytes");
    assert_eq!(finalized[0].data["original_bytes"], original_final, "closure event uses the real original byte count");
    assert_eq!(finalized[0].data["truncated"], truncated_final, "closure event reports the real truncated bit");
    assert_eq!(finalized[0].data["queue_len"], 3);
    assert_ne!(expected_final.len(), 0);
    let late = booted.host.voice_indication(gate.query(5, 84, "late after queued-behind final", None, NOW + 4_000).unwrap(), NOW + 4_000);
    assert_eq!(late.kind, VoiceAckKind::Rejected);
    assert_eq!(late.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(booted.transport.len(), 1);
    assert_eq!(other_events(&booted.host, "voice.query.finalized").len(), 1);
    booted.host.shutdown();
}


// ---------------------------------------------------------------------------
// Optional trusted validity (valid_until_us): half-open TTL at entry/admission
// ---------------------------------------------------------------------------

#[test]
fn voice_ttl_rejects_stale_entry_before_sequence_and_honors_half_open_boundary() {
    let gate = VoiceGate::local();
    // valid_until == now is already stale: rejected, zero dispatch, zero seq use.
    let mut expired_host = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let stale = gate.query(1, 1, "stale query", None, NOW).unwrap().with_valid_until_us(NOW);
    let ack = expired_host.host.voice_indication(stale, NOW);
    assert_eq!(ack.kind, VoiceAckKind::Rejected);
    assert_eq!(ack.reason.as_deref(), Some("stale_event"));
    assert_eq!(ack.round, None);
    assert_eq!(expired_host.transport.len(), 0);
    let rejected = other_events(&expired_host.host, "voice.rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["seq"], 1);
    assert_eq!(rejected[0].data["utterance_id"], 1);
    assert_eq!(rejected[0].data["reason"], "stale_event");
    assert_eq!(rejected[0].data["kind"], "rejected");
    // The stale entry consumed no sequence: the same seq is still usable once.
    let fresh = gate.query(1, 1, "fresh same seq", None, NOW).unwrap();
    let accepted = expired_host.host.voice_indication(fresh, NOW);
    assert_eq!(accepted.kind, VoiceAckKind::Accepted, "{accepted:?}");
    assert_eq!(expired_host.transport.len(), 1);
    assert_eq!(expired_host.transport.payload(0)["voice_query"]["text"], "fresh same seq");
    expired_host.host.shutdown();

    // Half-open: at valid_until - 1 it starts once; at valid_until a replay is stale.
    let mut boundary = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let query = gate.query(1, 7, "boundary query", None, NOW).unwrap().with_valid_until_us(NOW + 1);
    let accepted = boundary.host.voice_indication(query.clone(), NOW);
    assert_eq!(accepted.kind, VoiceAckKind::Accepted, "valid at valid_until - 1: {accepted:?}");
    assert_eq!(boundary.transport.len(), 1);
    let replay = boundary.host.voice_indication(query, NOW + 1);
    assert_eq!(replay.kind, VoiceAckKind::Rejected, "{replay:?}");
    assert_eq!(replay.reason.as_deref(), Some("stale_event"), "TTL precedes sequence replay at the deadline");
    assert_eq!(boundary.transport.len(), 1, "replay at valid_until executes nothing");
    assert_eq!(other_events(&boundary.host, "voice.query").len(), 1);
    boundary.host.shutdown();
}

#[test]
fn voice_ttl_expired_stop_and_redirect_do_not_execute_or_consume_sequence() {
    let gate = VoiceGate::local();
    // Expired Stop: no estop, no cancellation, no seq consumption. A later Stop
    // at valid_until - 1 runs exactly once; replay at valid_until is stale.
    let mut b = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let first = b.host.voice_indication(gate.query(1, 1, "active query", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    let stale_stop = gate.stop(2, 2, Some("stale stop"), NOW).unwrap().with_valid_until_us(NOW);
    let rejected = b.host.voice_indication(stale_stop, NOW);
    assert_eq!(rejected.kind, VoiceAckKind::Rejected);
    assert_eq!(rejected.reason.as_deref(), Some("stale_event"));
    assert!(!b.host.is_estopped(), "expired Stop must not estop the host");
    assert!(!b.transport.is_cancelled(0), "expired Stop must not cancel active work");
    assert_eq!(count_kind(&b.host, &EventKind::Estop), 0);
    let same_seq = b.host.voice_indication(gate.query(2, 3, "seq 2 still free", None, NOW + 1).unwrap(), NOW + 1);
    assert_eq!(same_seq.kind, VoiceAckKind::Queued, "expired Stop did not consume seq 2: {same_seq:?}");
    let live_stop = gate.stop(3, 4, Some("live stop"), NOW + 1).unwrap().with_valid_until_us(NOW + 2);
    let stopped = b.host.voice_indication(live_stop.clone(), NOW + 1);
    assert_eq!(stopped.kind, VoiceAckKind::Stopped, "valid at valid_until - 1: {stopped:?}");
    assert!(b.host.is_estopped());
    assert_eq!(count_kind(&b.host, &EventKind::Estop), 1);
    assert!(b.transport.is_cancelled(0));
    let replay = b.host.voice_indication(live_stop, NOW + 2);
    assert_eq!(replay.kind, VoiceAckKind::Rejected);
    assert_eq!(replay.reason.as_deref(), Some("stale_event"));
    assert_eq!(count_kind(&b.host, &EventKind::Estop), 1, "replay at valid_until never repeats estop");
    b.host.shutdown();

    // Expired Redirect: no cancellation, no redirected event, seq remains free.
    let mut r = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let target = r.host.voice_indication(gate.query(1, 1, "redirect target", None, NOW).unwrap(), NOW);
    assert_eq!(target.kind, VoiceAckKind::Accepted);
    let stale_redirect = gate.redirect(2, 2, &[1], NOW).unwrap().with_valid_until_us(NOW);
    let rejected = r.host.voice_indication(stale_redirect, NOW);
    assert_eq!(rejected.kind, VoiceAckKind::Rejected);
    assert_eq!(rejected.reason.as_deref(), Some("stale_event"));
    assert!(rejected.superseded.is_empty());
    assert!(!r.transport.is_cancelled(0));
    assert_eq!(other_events(&r.host, "voice.redirected").len(), 0);
    let live_redirect = gate.redirect(2, 2, &[1], NOW).unwrap().with_valid_until_us(NOW + 1);
    let redirected = r.host.voice_indication(live_redirect, NOW);
    assert_eq!(redirected.kind, VoiceAckKind::Redirected, "seq 2 was not consumed: {redirected:?}");
    assert_eq!(redirected.superseded, vec![1]);
    assert!(r.transport.is_cancelled(0));
    r.host.shutdown();
}

#[test]
fn expired_pending_final_is_dropped_at_admission_and_later_valid_pending_continues() {
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    let first = b.host.voice_indication(gate.query(1, 1, "occupier", None, NOW).unwrap(), NOW);
    assert_eq!(first.kind, VoiceAckKind::Accepted);
    let stale_final = gate.query_final(2, 2, "stale final", None, NOW).unwrap().with_valid_until_us(NOW + 10_000);
    let queued = b.host.voice_indication(stale_final.clone(), NOW);
    assert_eq!(queued.kind, VoiceAckKind::Queued, "{queued:?}");
    assert_eq!(other_events(&b.host, "voice.query.finalized").len(), 1);
    let fresh_final = gate.query_final(3, 3, "fresh final", None, NOW).unwrap().with_valid_until_us(NOW + 1_000_000);
    let queued = b.host.voice_indication(fresh_final, NOW);
    assert_eq!(queued.kind, VoiceAckKind::Queued, "{queued:?}");
    assert_eq!(queued.queue_len, 2);
    assert_eq!(b.transport.len(), 1);

    // Admission time reaches the first queued final's deadline while the voice
    // slot is still busy: it is dropped without a model request.
    b.host.step(NOW + 10_000);
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.len(), 1, "only the expired final is rejected: {rejected:?}");
    assert_eq!(rejected[0].data["utterance_id"], 2);
    assert_eq!(rejected[0].data["seq"], 2);
    assert_eq!(rejected[0].data["reason"], "stale_event");
    assert_eq!(rejected[0].data["kind"], "expired");
    assert!(!rejected[0].data.to_string().contains("stale final"));
    assert_eq!(b.transport.len(), 1, "the stale final never dispatches");
    assert_eq!(other_events(&b.host, "voice.query").len(), 1);

    // Replaying the expired final at/after its deadline is stale, not fresh work.
    let replay = b.host.voice_indication(stale_final, NOW + 10_000);
    assert_eq!(replay.kind, VoiceAckKind::Rejected);
    assert_eq!(replay.reason.as_deref(), Some("stale_event"));
    assert_eq!(b.transport.len(), 1);
    // A newer late final for the closed-and-expired utterance is typed rejected
    // and still never dispatches.
    let late = gate.query_final(4, 2, "late final after expiry", None, NOW + 10_000).unwrap();
    let late_ack = b.host.voice_indication(late, NOW + 10_000);
    assert_eq!(late_ack.kind, VoiceAckKind::Rejected);
    assert_eq!(late_ack.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(b.transport.len(), 1);

    // Release the first round: the later still-valid pending final is admitted.
    b.transport.complete(0);
    let mut now = NOW + 10_001;
    pump_until(&mut b.host, &mut now, |_| b.transport.len() >= 2);
    assert_eq!(b.transport.len(), 2);
    assert_eq!(b.transport.payload(1)["voice_query"]["utterance_id"], 3);
    assert_eq!(b.transport.payload(1)["voice_query"]["text"], "fresh final");
    for index in 0..b.transport.len() {
        let payload = b.transport.payload(index);
        assert_ne!(payload["voice_query"]["text"], "stale final");
    }
    assert_eq!(other_events(&b.host, "voice.query").len(), 2);
    b.transport.complete(1);
    pump_quiet(&mut b.host, &mut now);
    b.host.shutdown();
}

#[test]
fn expired_pending_slots_are_reclaimed_and_pending_updates_refresh_ttl() {
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 1, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    assert_eq!(b.host.voice_indication(gate.query(1, 1, "occupier", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let expiring = gate.query(2, 2, "expiring queued", None, NOW).unwrap().with_valid_until_us(NOW + 100);
    assert_eq!(b.host.voice_indication(expiring, NOW).kind, VoiceAckKind::Queued);
    // While the slot is still live, max_pending=1 rejects another utterance.
    let full = b.host.voice_indication(gate.query(3, 3, "full while live", None, NOW).unwrap(), NOW);
    assert_eq!(full.kind, VoiceAckKind::Rejected);
    assert_eq!(full.reason.as_deref(), Some("queue_full"));
    // At the deadline a direct Query (WITHOUT any prior host step) sweeps the
    // expired slot before max_pending and before recipient sync.
    let reclaimed = b.host.voice_indication(gate.query(4, 4, "reclaims slot", None, NOW + 100).unwrap().with_valid_until_us(NOW + 200), NOW + 100);
    assert_eq!(reclaimed.kind, VoiceAckKind::Queued, "expired slot is reclaimed by direct pre-sweep, not queue_full: {reclaimed:?}");
    assert_eq!(reclaimed.queue_len, 1);
    let rejected = other_events(&b.host, "voice.rejected");
    let expired_q2: Vec<_> = rejected.iter().filter(|event| event.data["utterance_id"] == 2).collect();
    assert_eq!(expired_q2.len(), 1);
    assert_eq!(expired_q2[0].data["reason"], "stale_event");
    assert_eq!(expired_q2[0].data["kind"], "expired");
    assert_eq!(expired_q2[0].data["seq"], 2);
    // An update at valid_until - 1 refreshes the stored deadline before sweeping.
    let refreshed = b.host.voice_indication(
        gate.query(5, 4, "refreshed before deadline", None, NOW + 199).unwrap().with_valid_until_us(NOW + 300),
        NOW + 199,
    );
    assert_eq!(refreshed.kind, VoiceAckKind::Updated, "{refreshed:?}");
    assert_eq!(refreshed.queue_len, 1);
    // The old deadline (NOW+200) no longer expires the refreshed utterance.
    b.host.step(NOW + 200);
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.iter().filter(|event| event.data["utterance_id"] == 4).count(), 0, "refresh moved TTL to NOW+300");
    assert_eq!(b.transport.len(), 1);
    // At the refreshed deadline it is dropped without a model request.
    b.host.step(NOW + 300);
    let rejected = other_events(&b.host, "voice.rejected");
    let expired = rejected.iter().find(|event| event.data["utterance_id"] == 4).expect("refreshed item expires at its new deadline");
    assert_eq!(expired.data["reason"], "stale_event");
    assert_eq!(expired.data["kind"], "expired");
    assert_eq!(expired.data["seq"], 5, "reported seq is the refreshed pending seq");
    assert_eq!(b.transport.len(), 1);
    b.transport.complete(0);
    let mut now = NOW + 301;
    pump_quiet(&mut b.host, &mut now);
    assert_eq!(b.transport.len(), 1, "neither expired pending utterance dispatches");
    b.host.shutdown();
}

#[test]
fn expired_pending_voice_does_not_block_unrelated_trigger_work() {
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(voice_on()),
        admission(10, 20, 1, 2),
        vec![
            trigger("other", json!({"rpm_class": "shared"}), NORMAL_RIGHTS, "reactor"),
            voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor"),
        ],
    ));
    assert_eq!(b.host.voice_indication(gate.query(1, 1, "busy voice", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let expiring = gate.query_final(2, 2, "expired queued", None, NOW).unwrap().with_valid_until_us(NOW + 1);
    assert_eq!(b.host.voice_indication(expiring, NOW).kind, VoiceAckKind::Queued);
    b.host.step(NOW + 1);
    assert_eq!(other_events(&b.host, "voice.rejected").len(), 1);
    assert_eq!(b.transport.len(), 1);
    // The expired voice queue entry neither holds a normal slot nor stops the
    // shared Trigger from starting its own work at the same admission point.
    let delivered = b.host.deliver(Event::ExternalChannel { channel: "other".into() }, NOW + 1);
    assert_eq!(delivered, 1, "unrelated shared Trigger still receives its event");
    let mut now = NOW + 2;
    pump_until(&mut b.host, &mut now, |_| b.transport.len() >= 2);
    // The unrelated shared Trigger sends a plain prompt rather than a voice JSON
    // payload, so inspect request text directly instead of ManualTransport::payload.
    let texts: Vec<String> = b.transport.requests().iter().filter_map(|request| {
        request.input.last().and_then(|item| item["content"][0]["text"].as_str()).map(str::to_owned)
    }).collect();
    let voice_payloads: Vec<Value> = texts.iter().filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|value| value["voice_query"].is_object()).collect();
    assert!(voice_payloads.iter().any(|payload| payload["voice_query"]["text"] == "busy voice"));
    assert!(!voice_payloads.iter().any(|payload| payload["voice_query"]["text"] == "expired queued"));
    assert!(!texts.iter().any(|text| text.contains("expired queued")));
    b.host.shutdown();
}


#[test]
fn pending_update_at_exact_old_deadline_refreshes_before_any_sweep() {
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 1, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    assert_eq!(b.host.voice_indication(gate.query(1, 1, "occupier", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let old = gate.query(2, 2, "old pending at deadline", None, NOW).unwrap().with_valid_until_us(NOW + 100);
    assert_eq!(b.host.voice_indication(old, NOW).kind, VoiceAckKind::Queued);
    // Exactly at the old deadline, a fresh revision of the SAME pending id is
    // kept for update-before-sweep and refreshes its deadline.
    let fresh = gate.query(3, 2, "refreshed at old deadline", None, NOW + 100).unwrap().with_valid_until_us(NOW + 200);
    let refreshed = b.host.voice_indication(fresh, NOW + 100);
    assert_eq!(refreshed.kind, VoiceAckKind::Updated, "{refreshed:?}");
    assert_eq!(refreshed.queue_len, 1);
    assert!(other_events(&b.host, "voice.rejected").is_empty(), "the update target was not expired at its old deadline");
    b.host.step(NOW + 199);
    assert!(other_events(&b.host, "voice.rejected").is_empty(), "the refreshed deadline is still live at valid_until - 1");
    assert_eq!(b.transport.len(), 1);
    b.host.step(NOW + 200);
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.len(), 1, "the refreshed item expires exactly at its new deadline: {rejected:?}");
    assert_eq!(rejected[0].data["utterance_id"], 2);
    assert_eq!(rejected[0].data["seq"], 3, "reports the refreshed pending seq");
    assert_eq!(rejected[0].data["reason"], "stale_event");
    assert_eq!(rejected[0].data["kind"], "expired");
    assert_eq!(b.transport.len(), 1);
    b.transport.complete(0);
    let mut now = NOW + 201;
    pump_quiet(&mut b.host, &mut now);
    assert_eq!(b.transport.len(), 1, "the refreshed-then-expired utterance never dispatches");
    b.host.shutdown();
}

#[test]
fn next_wake_offers_exact_earliest_pending_deadline_without_early_expiry() {
    let gate = VoiceGate::local();
    let mut b = boot_doc(doc(
        Some(json!({"enabled": true, "max_pending": 2, "max_utterance_bytes": 64})),
        admission(10, 20, 1, 1),
        vec![voice_trigger(json!({"rpm_class": "voice"}), ALL_RIGHTS, "reactor")],
    ));
    assert_eq!(b.host.voice_indication(gate.query(1, 1, "occupier", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let early = gate.query(2, 2, "expires at 500", None, NOW).unwrap().with_valid_until_us(NOW + 500);
    assert_eq!(b.host.voice_indication(early, NOW).kind, VoiceAckKind::Queued);
    let late = gate.query(3, 3, "expires at 900", None, NOW).unwrap().with_valid_until_us(NOW + 900);
    assert_eq!(b.host.voice_indication(late, NOW).kind, VoiceAckKind::Queued);
    assert_eq!(b.host.next_wake_us(), Some(NOW + 500), "the earliest pending deadline is offered exactly");
    b.host.step(NOW + 499);
    assert!(other_events(&b.host, "voice.rejected").is_empty(), "no early expiry at valid_until - 1");
    assert_eq!(b.transport.len(), 1);
    b.host.step(NOW + 500);
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.len(), 1, "only the earliest item expired at NOW+500: {rejected:?}");
    assert_eq!(rejected[0].data["utterance_id"], 2);
    assert_eq!(rejected[0].data["seq"], 2);
    assert_eq!(rejected[0].data["reason"], "stale_event");
    assert_eq!(rejected[0].data["kind"], "expired");
    assert_eq!(b.transport.len(), 1);
    b.host.step(NOW + 900);
    let rejected = other_events(&b.host, "voice.rejected");
    assert_eq!(rejected.len(), 2, "the later item still expires at its own deadline: {rejected:?}");
    assert_eq!(rejected[1].data["utterance_id"], 3);
    assert_eq!(rejected[1].data["seq"], 3);
    assert_eq!(rejected[1].data["reason"], "stale_event");
    assert_eq!(rejected[1].data["kind"], "expired");
    assert_eq!(b.transport.len(), 1);
    b.host.shutdown();
}

#[test]
fn expired_pending_is_swept_before_owner_change_on_direct_query() {
    let mut b = two_voice_subscribers(10);
    let gate = VoiceGate::local();
    assert_eq!(b.host.voice_indication(gate.query(1, 1, "occupy the old owner", None, NOW).unwrap(), NOW).kind, VoiceAckKind::Accepted);
    let expiring = gate.query_final(2, 2, "expired before rebind", None, NOW).unwrap().with_valid_until_us(NOW + 100);
    assert_eq!(b.host.voice_indication(expiring, NOW).kind, VoiceAckKind::Queued);
    let live = gate.query_final(3, 3, "live old owner", None, NOW + 1).unwrap();
    assert_eq!(b.host.voice_indication(live, NOW + 1).kind, VoiceAckKind::Queued);
    // Rebind the voice owner and immediately send a direct Query at the old
    // deadline, without any intervening host step.
    let next = b.handles[1];
    b.host.kernel_mut().bind_voice(next).unwrap();
    let fresh = gate.query_final(4, 4, "new owner speech", None, NOW + 100).unwrap();
    let ack = b.host.voice_indication(fresh, NOW + 100);
    assert_eq!(ack.kind, VoiceAckKind::Queued, "{ack:?}");
    assert_eq!(ack.queue_len, 1);
    let rejected = other_events(&b.host, "voice.rejected");
    let order: Vec<(u64, &str, &str)> = rejected.iter().map(|event| (
        event.data["utterance_id"].as_u64().unwrap(),
        event.data["reason"].as_str().unwrap(),
        event.data["kind"].as_str().unwrap(),
    )).collect();
    assert_eq!(order, vec![(2, "stale_event", "expired"), (3, "voice_owner_changed", "rejected")],
        "direct-Query sweep reports expired before the remaining owner_changed item");
    assert_eq!(b.transport.len(), 1);
    // Release the old in-flight round: only the new owner's fresh speech starts.
    b.transport.complete(0);
    let mut now = NOW + 101;
    pump_until(&mut b.host, &mut now, |_| b.transport.len() >= 2);
    assert_eq!(b.transport.len(), 2);
    assert_eq!(b.transport.payload(1)["voice_query"]["utterance_id"], 4);
    assert_eq!(b.transport.payload(1)["voice_query"]["text"], "new owner speech");
    for index in 0..b.transport.len() {
        let payload = b.transport.payload(index);
        assert_ne!(payload["voice_query"]["text"], "expired before rebind");
        assert_ne!(payload["voice_query"]["text"], "live old owner");
    }
    b.host.shutdown();
}

#[test]
fn voice_config_validation_pins_channel_pending_and_utterance_boundaries() {
    let check = |voice: Option<Value>| {
        HostConfig::check(&doc(voice, admission(0, 4, 0, 2), vec![]).to_string(), NOW)
    };
    let (off, _) = check(None).expect("omitting voice keeps the defaults");
    assert!(!off.voice.enabled);
    assert_eq!(off.voice.channel, "voice");
    assert_eq!(
        (off.voice.max_pending, off.voice.max_utterance_bytes),
        (8, 8192)
    );

    let (upper, _) = check(Some(json!({
        "enabled": true,
        "channel": "é".repeat(64),
        "max_pending": 1024,
        "max_utterance_bytes": 1_048_576,
    })))
    .expect("inclusive upper bounds are accepted");
    assert!(upper.voice.enabled);
    assert_eq!(upper.voice.channel.len(), 128);
    assert_eq!(upper.voice.max_pending, 1024);
    assert_eq!(upper.voice.max_utterance_bytes, 1_048_576);

    let (lower, _) = check(Some(json!({
        "channel": "v",
        "max_pending": 1,
        "max_utterance_bytes": 1,
    })))
    .expect("inclusive lower bounds are accepted");
    assert_eq!(lower.voice.channel, "v");
    assert_eq!(lower.voice.max_pending, 1);
    assert_eq!(lower.voice.max_utterance_bytes, 1);

    for (voice, path, message) in [
        (
            json!({"channel": ""}),
            "voice.channel",
            "the voice channel must be 1..=128 non-blank bytes",
        ),
        (
            json!({"channel": "   "}),
            "voice.channel",
            "the voice channel must be 1..=128 non-blank bytes",
        ),
        (
            json!({"channel": "v".repeat(129)}),
            "voice.channel",
            "the voice channel must be 1..=128 non-blank bytes",
        ),
        (
            json!({"max_pending": 0}),
            "voice.max_pending",
            "voice.max_pending must be 1..=1024, got 0",
        ),
        (
            json!({"max_pending": 1025}),
            "voice.max_pending",
            "voice.max_pending must be 1..=1024, got 1025",
        ),
        (
            json!({"max_utterance_bytes": 0}),
            "voice.max_utterance_bytes",
            "voice.max_utterance_bytes must be 1..=1048576, got 0",
        ),
        (
            json!({"max_utterance_bytes": 1_048_577}),
            "voice.max_utterance_bytes",
            "voice.max_utterance_bytes must be 1..=1048576, got 1048577",
        ),
    ] {
        let errors = check(Some(voice.clone())).expect_err("out-of-range voice policy is rejected");
        assert_eq!(
            errors.len(),
            1,
            "only the voice field fails for {voice}: {errors:?}"
        );
        assert_eq!(errors[0].path, path, "{voice}");
        assert_eq!(errors[0].message, message, "{voice}");
    }
}
