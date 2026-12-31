//! Credential-free Ring2 intent suggestion contract.
//!
//! The adapter is deliberately advisory. It consumes a bounded final transcript,
//! checks the upstream input revision, and emits a provenance-rich suggestion.
//! It has no model, device, filesystem, or network capability. A later executor
//! must independently gate any effect and must re-check the input revision.

use hyperreactor_kernel::{
    contract::{
        config::{ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind},
        TriggerConfig,
    },
    entries::Access,
    host::{
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput},
        Host, HostDeps, ManualClock,
    },
    obs::{EventBus, EventKind},
    programs::{Limits, Policy as QueuePolicy},
    transport::testing::ScriptedTransport,
    Handle, Rights, Ring,
};
use serde_json::{json, Value};
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const ADAPTER_ID: u64 = 9_200;
const RECEIVER_ID: u64 = 9_201;
const MODEL_REVISION: &str = "rule-ring2-v1";

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/intent-suggestion.json"))
        .expect("intent suggestion fixture is valid JSON")
}

fn trigger_config(source: &str, program: u64, function: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: source.to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: program,
        version: Some(1),
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(32);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn registry(received: Arc<Mutex<Vec<Value>>>) -> ProgramRegistry {
    let suggest = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let payload = ctx.args().ok_or("missing_transcript_payload")?;
        let object = payload
            .as_object()
            .ok_or("transcript_payload_must_be_object")?;
        let utterance_id = object
            .get("utterance_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or("invalid_utterance_id")?;
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 4096)
            .ok_or("transcript_text_too_long_or_empty")?;
        if text.chars().any(char::is_control) {
            return Err("transcript_contains_control_character".to_owned());
        }
        let input_revision = object
            .get("input_revision")
            .and_then(Value::as_u64)
            .ok_or("missing_input_revision")?;
        let current_revision = object
            .get("current_revision")
            .and_then(Value::as_u64)
            .ok_or("missing_current_revision")?;
        if input_revision != current_revision {
            return Err("stale_input_revision".to_owned());
        }
        let captured_at_us = object
            .get("captured_at_us")
            .and_then(Value::as_u64)
            .ok_or("missing_captured_at_us")?;

        let normalized = text.trim();
        let (label, confidence) = if normalized.starts_with("stop")
            || normalized.starts_with("停止")
            || normalized.starts_with("取消")
        {
            ("stop", 0.95)
        } else if normalized.starts_with("改成")
            || normalized.starts_with("改为")
            || normalized.starts_with("redirect")
        {
            ("redirect", 0.86)
        } else if normalized.ends_with('?')
            || normalized.ends_with('？')
            || normalized.starts_with("查询")
            || normalized.starts_with("what ")
        {
            ("query", 0.78)
        } else {
            ("abstain", 0.20)
        };
        let suggestion = json!({
            "utterance_id": utterance_id,
            "label": label,
            "confidence": confidence,
            "abstained": label == "abstain",
            "source": "voice.transcript.final",
            "model_revision": MODEL_REVISION,
            "input_revision": input_revision,
            "captured_at_us": captured_at_us,
        });
        ctx.signal("intent.suggestion", suggestion)
            .map_err(|error| format!("suggestion_signal_failed:{error:?}"))?;
        Ok(())
    });
    let received_for_entry = received;
    let receive = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let payload = ctx.args().ok_or("missing_suggestion_payload")?.clone();
        received_for_entry
            .lock()
            .map_err(|_| "receiver_lock_poisoned".to_owned())?
            .push(payload);
        Ok(())
    });
    let limits = Limits {
        concurrency: NonZeroUsize::new(2).expect("nonzero"),
        pending_per_trigger: NonZeroUsize::new(8).expect("nonzero"),
        default: QueuePolicy::Ordered,
        rights: Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL,
    };
    let entry =
        |name: &str, body: Arc<dyn Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync>| {
            EntrySpec {
                name: name.to_owned(),
                access: Access::Concurrent(2.try_into().expect("nonzero")),
                default: QueuePolicy::Ordered,
                rights: Rights::FIRE
                    | Rights::RENEW
                    | Rights::COMMIT
                    | Rights::RUN
                    | Rights::SIGNAL,
                body: Body::Thread(body),
            }
        };
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(ADAPTER_ID, limits).entry(entry("suggest", suggest)));
    registry.install(
        ProgramSpec::new(
            RECEIVER_ID,
            Limits {
                concurrency: NonZeroUsize::new(2).expect("nonzero"),
                pending_per_trigger: NonZeroUsize::new(8).expect("nonzero"),
                default: QueuePolicy::Ordered,
                rights: Rights::FIRE
                    | Rights::RENEW
                    | Rights::COMMIT
                    | Rights::RUN
                    | Rights::SIGNAL,
            },
        )
        .entry(entry("receive", receive)),
    );
    registry
}

fn host(
    received: Arc<Mutex<Vec<Value>>>,
) -> (Host, Arc<ManualClock>, Arc<RecordingDevice>, EventBus) {
    let clock = Arc::new(ManualClock::new(NOW));
    let bus = EventBus::new(1 << 14);
    let device = Arc::new(RecordingDevice::default());
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(ScriptedTransport::new(Vec::new()))),
            bus: bus.clone(),
            programs: registry(received),
            runners: Vec::new(),
            clock: clock.clone(),
        },
    );
    (host, clock, device, bus)
}

fn pump(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(host) {
        assert!(Instant::now() < deadline, "intent fixture did not settle");
        host.step(clock.advance(1_000));
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn register_pair(host: &mut Host, now: u64) -> (Handle, Handle) {
    let rights = Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL;
    let adapter = host
        .register(
            0,
            Ring::Reactor,
            rights,
            Arc::new(trigger_config(
                "voice.transcript.final",
                ADAPTER_ID,
                "suggest",
            )),
            now,
        )
        .expect("adapter Trigger registers");
    let receiver = host
        .register(
            1,
            Ring::Reactor,
            rights,
            Arc::new(trigger_config("intent.suggestion", RECEIVER_ID, "receive")),
            now,
        )
        .expect("receiver Trigger registers");
    (adapter, receiver)
}

#[test]
fn fixture_declares_provenance_and_side_effect_boundaries() {
    let fixture = fixture();
    assert_eq!(fixture["schema"], "hyperreactor.intent-suggestion.v1");
    assert_eq!(fixture["input_signal"], "voice.transcript.final");
    assert_eq!(fixture["output_signal"], "intent.suggestion");
    assert_eq!(fixture["model_revision"], MODEL_REVISION);
    assert_eq!(fixture["limits"]["max_text_bytes"], 4096);
    assert_eq!(fixture["effects"]["device"], false);
    assert_eq!(fixture["effects"]["network"], false);
    assert_eq!(fixture["effects"]["filesystem"], false);
}

#[test]
fn valid_input_emits_advisory_suggestion_with_provenance() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let (mut host, clock, device, bus) = host(received.clone());
    let (adapter, receiver) = register_pair(&mut host, clock.now());
    assert_eq!(
        host.deliver_signal_with_payload(
            "voice.transcript.final",
            json!({
                "utterance_id": "utt-7", "text": "停止当前任务", "input_revision": 4,
                "current_revision": 4, "captured_at_us": 1_000_123,
            }),
            clock.now()
        )
        .expect("transcript is admitted"),
        1
    );
    pump(&mut host, &clock, |_| received.lock().unwrap().len() == 1);
    let suggestion = received.lock().unwrap()[0].clone();
    assert_eq!(suggestion["label"], "stop");
    assert_eq!(suggestion["abstained"], false);
    assert_eq!(suggestion["model_revision"], MODEL_REVISION);
    assert_eq!(suggestion["input_revision"], 4);
    assert_eq!(suggestion["captured_at_us"], 1_000_123);
    assert!(suggestion["confidence"].as_f64().unwrap() >= 0.9);
    assert!(
        device.acts().is_empty(),
        "advisory path has no device effects"
    );
    assert!(bus
        .snapshot(0)
        .iter()
        .any(|event| event.trigger == Some(adapter)
            && matches!(
                event.kind,
                EventKind::RoundCommitted | EventKind::RoundFinished
            )));
    assert!(bus
        .snapshot(0)
        .iter()
        .any(|event| event.trigger == Some(receiver)
            && matches!(
                event.kind,
                EventKind::RoundCommitted | EventKind::RoundFinished
            )));
}

#[test]
fn low_confidence_is_explicit_abstention() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let (mut host, clock, device, _) = host(received.clone());
    register_pair(&mut host, clock.now());
    host.deliver_signal_with_payload(
        "voice.transcript.final",
        json!({
            "utterance_id": "utt-8", "text": "请继续", "input_revision": 1,
            "current_revision": 1, "captured_at_us": 1_000_124,
        }),
        clock.now(),
    )
    .expect("transcript is admitted");
    pump(&mut host, &clock, |_| received.lock().unwrap().len() == 1);
    let suggestion = received.lock().unwrap()[0].clone();
    assert_eq!(suggestion["label"], "abstain");
    assert_eq!(suggestion["abstained"], true);
    assert!(suggestion["confidence"].as_f64().unwrap() < 0.5);
    assert!(device.acts().is_empty());
}

#[test]
fn stale_revision_is_refused_before_any_suggestion() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let (mut host, clock, device, bus) = host(received.clone());
    let (adapter, _) = register_pair(&mut host, clock.now());
    host.deliver_signal_with_payload(
        "voice.transcript.final",
        json!({
            "utterance_id": "utt-stale", "text": "停止当前任务", "input_revision": 2,
            "current_revision": 3, "captured_at_us": 1_000_125,
        }),
        clock.now(),
    )
    .expect("outer signal is admitted for validation");
    pump(&mut host, &clock, |_| {
        bus.snapshot(0).iter().any(|event| {
            event.trigger == Some(adapter)
                && event.kind == EventKind::RoundAborted
                && event.data["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("stale_input_revision")
        })
    });
    assert!(received.lock().unwrap().is_empty());
    assert!(device.acts().is_empty());
}

#[test]
fn malformed_or_oversized_input_is_rejected_without_egress() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let (mut host, clock, device, bus) = host(received.clone());
    let (adapter, _) = register_pair(&mut host, clock.now());
    for payload in [
        json!({"utterance_id": "utt-empty", "text": "", "input_revision": 1, "current_revision": 1, "captured_at_us": 1_000_126}),
        json!({"utterance_id": "utt-large", "text": "x".repeat(4097), "input_revision": 1, "current_revision": 1, "captured_at_us": 1_000_127}),
    ] {
        host.deliver_signal_with_payload("voice.transcript.final", payload, clock.now())
            .expect("outer signal is admitted for validation");
    }
    pump(&mut host, &clock, |_| {
        bus.snapshot(0)
            .iter()
            .filter(|event| event.trigger == Some(adapter) && event.kind == EventKind::RoundAborted)
            .count()
            >= 1
    });
    assert!(bus.snapshot(0).iter().any(|event| {
        event.trigger == Some(adapter)
            && event.kind == EventKind::RoundAborted
            && event.data["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("empty")
    }));
    assert!(received.lock().unwrap().is_empty());
    assert!(device.acts().is_empty());
}
