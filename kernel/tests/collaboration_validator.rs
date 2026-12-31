//! Program -> signal -> approval-gated model composition for collaboration reports.
//!
//! The validator is deliberately a small pure program. It accepts a bounded
//! report payload, rejects duplicate `run_id` values, and emits only a
//! normalized `collab.report.validated` signal. The summary model remains on a
//! separate signal and is never started by validation alone.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ProgramRef, Protocol, RenewMode, SignalSpec, SourceKind,
            TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind},
    programs::{Limits, Policy as QueuePolicy},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const VALIDATOR_ID: u64 = 9_100;
const MODEL: &str = "deepseek-v4.1-flash-eco-1214";

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/collaboration-validator.json"))
        .expect("validator fixture is valid JSON")
}

fn validator_config() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "collab.report.submitted".to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: VALIDATOR_ID,
        version: Some(1),
        function: "validate".to_owned(),
    });
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn summary_config() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.identity.labels = vec!["read-only".to_owned(), "approval-gated".to_owned()];
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "collab.approved".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.provider = Some("opendesign-amr-pro".to_owned());
    config.inference.model = Some(MODEL.to_owned());
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "Summarize this validated report only after explicit operator approval."
                .to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..Default::default()
        },
    ];
    config.input.tools.core = false;
    config.input.tools.tail.clear();
    config.output.free_text = true;
    config.output.actions.clear();
    config.output.macros.clear();
    config.output.lifecycle.clear();
    config.output.max_actions = 1;
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn registry() -> ProgramRegistry {
    let seen = Arc::new(Mutex::new(HashSet::<String>::new()));
    let validate = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let report = ctx.args().ok_or("missing_report_payload")?;
        let object = report.as_object().ok_or("report_payload_must_be_object")?;
        let run_id = object
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or("invalid_run_id")?;
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 64)
            .ok_or("invalid_role")?;
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 8 * 1024)
            .ok_or("report_text_too_long_or_empty")?;
        let report_ref = object
            .get("report_ref")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .ok_or("invalid_report_ref")?;
        let mut seen = seen.lock().map_err(|_| "dedupe_lock_poisoned")?;
        if !seen.insert(run_id.to_owned()) {
            return Err("duplicate_run_id".to_owned());
        }
        if seen.len() > 1024 {
            seen.remove(run_id);
            return Err("dedupe_capacity".to_owned());
        }
        drop(seen);
        ctx.signal(
            "collab.report.validated",
            json!({"run_id": run_id, "role": role, "report_ref": report_ref, "text": text}),
        )
        .map_err(|error| format!("validated_signal_failed:{error:?}"))?;
        Ok(())
    });
    let limits = Limits {
        concurrency: NonZeroUsize::new(2).expect("nonzero"),
        pending_per_trigger: NonZeroUsize::new(8).expect("nonzero"),
        default: QueuePolicy::Ordered,
        rights: Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL,
    };
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(VALIDATOR_ID, limits).entry(EntrySpec {
        name: "validate".to_owned(),
        access: Access::Concurrent(2.try_into().expect("nonzero")),
        default: QueuePolicy::Ordered,
        rights: Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL,
        body: Body::Thread(validate),
    }));
    registry
}

fn host(transport: ScriptedTransport) -> (Host, Arc<ManualClock>, Arc<RecordingDevice>, EventBus) {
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
            model: Some(Arc::new(transport)),
            bus: bus.clone(),
            programs: registry(),
            runners: Vec::new(),
            clock: clock.clone(),
        },
    );
    (host, clock, device, bus)
}

fn pump(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(host) {
        assert!(
            Instant::now() < deadline,
            "validator fixture did not settle"
        );
        host.step(clock.advance(1_000));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn fixture_declares_dedupe_and_approval_boundaries() {
    let fixture = fixture();
    assert_eq!(fixture["schema"], "hyperreactor.collaboration-validator.v1");
    assert_eq!(fixture["submitted_signal"], "collab.report.submitted");
    assert_eq!(fixture["validated_signal"], "collab.report.validated");
    assert_eq!(fixture["dedupe_key"], "run_id");
    assert_eq!(fixture["max_seen_run_ids"], 1024);
    assert_eq!(fixture["max_text_bytes"], 8192);
    assert_eq!(fixture["effects"]["device"], false);
    assert!(
        fixture["approval"]
            .as_str()
            .unwrap()
            .contains("collab.approved")
    );
}

#[test]
fn validator_normalizes_once_and_summary_remains_approval_gated() {
    let transport = ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::TextDelta("validated summary".to_owned())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]);
    let requests = transport.clone();
    let (mut host, clock, device, bus) = host(transport);
    let validator = host
        .register(
            0,
            Ring::Reactor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN | Rights::SIGNAL,
            Arc::new(validator_config()),
            NOW,
        )
        .expect("validator Trigger registers");
    let summary = host
        .register(
            1,
            Ring::Reactor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::INFERENCE,
            Arc::new(summary_config()),
            NOW,
        )
        .expect("summary Trigger registers");
    let report = json!({
        "run_id": "run-42",
        "role": "navigation",
        "report_ref": "navigation#1",
        "text": "caller path is host::deliver"
    });
    assert_eq!(
        host.deliver_signal_with_payload("collab.report.submitted", report.clone(), clock.now())
            .expect("bounded report is admitted"),
        1
    );
    pump(&mut host, &clock, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    assert_eq!(
        requests.requests().len(),
        0,
        "validation alone cannot start the approval-gated summary"
    );
    assert!(
        device.acts().is_empty(),
        "validator and summary have no device effects"
    );
    let events = bus.snapshot(0);
    assert!(events.iter().any(|event| {
        event.trigger == Some(validator)
            && matches!(
                event.kind,
                EventKind::RoundCommitted | EventKind::RoundFinished
            )
    }));

    host.deliver_signal_with_payload(
        "collab.approved",
        json!({
            "approval_id": "approval-1",
            "run_id": "run-42",
            "role": "navigation",
            "report_ref": "navigation#1",
            "text": "caller path is host::deliver"
        }),
        clock.now(),
    )
    .expect("operator approval signal is bounded");
    pump(&mut host, &clock, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    assert_eq!(
        requests.requests().len(),
        1,
        "approved report reaches summary once"
    );
    let input = serde_json::to_string(&requests.requests()[0].input).expect("request input JSON");
    assert!(input.contains("run-42") && input.contains("navigation#1"));
    let events = bus.snapshot(0);
    assert!(events.iter().any(|event| {
        event.trigger == Some(summary)
            && matches!(
                event.kind,
                EventKind::RoundCommitted | EventKind::RoundFinished
            )
    }));

    assert_eq!(
        host.deliver_signal_with_payload("collab.report.submitted", report, clock.now())
            .expect("duplicate report signal is admitted for program validation"),
        1
    );
    pump(&mut host, &clock, |host| {
        host.bus().snapshot(0).iter().any(|event| {
            event.trigger == Some(validator)
                && event.kind == EventKind::RoundAborted
                && event.data["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("duplicate_run_id")
        })
    });
    assert_eq!(
        requests.requests().len(),
        1,
        "duplicate run_id cannot reach summary"
    );

    let oversized = json!({
        "run_id": "run-43",
        "role": "test-plan",
        "report_ref": "test-plan#1",
        "text": "x".repeat(8 * 1024 + 1)
    });
    assert_eq!(
        host.deliver_signal_with_payload("collab.report.submitted", oversized, clock.now())
            .expect("bounded outer payload is admitted"),
        1
    );
    pump(&mut host, &clock, |host| {
        host.bus().snapshot(0).iter().any(|event| {
            event.trigger == Some(validator)
                && event.kind == EventKind::RoundAborted
                && event.data["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("report_text_too_long")
        })
    });
    assert_eq!(
        requests.requests().len(),
        1,
        "invalid report cannot reach summary"
    );
}
