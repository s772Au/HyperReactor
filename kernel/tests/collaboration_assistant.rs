//! Offline composition fixture for the low-risk collaboration assistants.
//!
//! The first two model Triggers share `collab.request` and run in parallel.
//! The summary Trigger listens on a separate `collab.approved` signal, so an
//! operator approval is required before it starts. All routes are named in the
//! JSON fixture, while this test substitutes ScriptedTransport and never reads
//! credentials or opens a network connection.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, SignalSpec, SourceKind, TargetKind,
        },
    },
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::RecordingOutput},
    obs::{EventBus, EventKind},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const MODEL: &str = "deepseek-v4.1-flash-eco-1214";

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/collaboration-assistant.json"))
        .expect("collaboration fixture is valid JSON")
}

fn role_config(provider: &str, text: &str, source: SourceKind, name: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.identity.labels = vec!["read-only".to_owned(), name.to_owned()];
    config.source.kind = source;
    match source {
        SourceKind::External => {
            config.source.external = Some(ExternalSpec {
                channel: "collab.request".to_owned(),
            })
        }
        SourceKind::Signal => {
            config.source.signal = Some(SignalSpec {
                name: "collab.approved".to_owned(),
            })
        }
        _ => unreachable!("fixture roles use only external and signal sources"),
    }
    config.target.kind = TargetKind::Llm;
    config.inference.provider = Some(provider.to_owned());
    config.inference.model = Some(MODEL.to_owned());
    config.inference.effort = hyperreactor_kernel::contract::config::Effort::Max;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..Default::default()
    }];
    if source == SourceKind::Signal {
        config.input.blocks.push(BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..Default::default()
        });
    }
    config.input.tools.core = false;
    config.input.tools.tail.clear();
    config.output.free_text = true;
    config.output.actions.clear();
    config.output.macros.clear();
    config.output.lifecycle.clear();
    config.output.max_actions = 1;
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Once;
    config
}

fn host(
    transport: ScriptedTransport,
) -> (
    Host,
    Arc<ManualClock>,
    Arc<hyperreactor_kernel::host::testing::RecordingDevice>,
) {
    let device = Arc::new(hyperreactor_kernel::host::testing::RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let clock = Arc::new(ManualClock::new(NOW));
    let host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output,
            model: Some(Arc::new(transport)),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: clock.clone(),
        },
    );
    (host, clock, device)
}

fn pump(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(host) {
        assert!(
            Instant::now() < deadline,
            "collaboration fixture did not settle"
        );
        host.step(clock.advance(1_000));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn fixture_declares_three_keyless_routes_and_read_only_triggers() {
    let fixture = fixture();
    assert_eq!(fixture["schema"], "hyperreactor.collaboration-assistant.v1");
    let providers = fixture["providers"].as_array().expect("providers");
    assert_eq!(providers.len(), 3);
    assert!(
        providers
            .iter()
            .all(|provider| provider["key_env"].is_string())
    );
    assert!(
        providers
            .iter()
            .all(|provider| provider.get("key").is_none())
    );
    assert!(providers.iter().all(|provider| {
        provider["base_url"] == "https://amr-link.open-design.ai/v1/responses"
    }));
    let triggers = fixture["triggers"].as_array().expect("triggers");
    assert_eq!(triggers.len(), 3);
    for trigger in triggers {
        let config = TriggerConfig::from_value(trigger).expect("trigger fragment parses");
        hyperreactor_kernel::contract::validate::validate_at(&config, NOW)
            .expect("trigger fragment satisfies the contract");
        assert!(!config.input.tools.core && config.input.tools.tail.is_empty());
        assert!(config.output.actions.is_empty() && config.output.macros.is_empty());
    }
}

#[test]
fn parallel_read_only_roles_and_approval_gate_are_audited() {
    let scripts = vec![
        vec![
            Step::Event(TransportEvent::TextDelta("navigation report".into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![
            Step::Event(TransportEvent::TextDelta("test plan report".into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![
            Step::Event(TransportEvent::TextDelta("approved summary".into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
    ];
    let transport = ScriptedTransport::new(scripts);
    let (mut host, clock, device) = host(transport.clone());
    let rights = Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::INFERENCE;
    let navigation = host
        .register(
            0,
            Ring::Reactor,
            rights,
            Arc::new(role_config(
                "opendesign-amr-go-1",
                "navigate",
                SourceKind::External,
                "navigation",
            )),
            NOW,
        )
        .unwrap();
    let test_plan = host
        .register(
            1,
            Ring::Reactor,
            rights,
            Arc::new(role_config(
                "opendesign-amr-go-2",
                "plan",
                SourceKind::External,
                "test-plan",
            )),
            NOW,
        )
        .unwrap();
    let summary = host
        .register(
            2,
            Ring::Reactor,
            rights,
            Arc::new(role_config(
                "opendesign-amr-pro",
                "summarize",
                SourceKind::Signal,
                "summary",
            )),
            NOW,
        )
        .unwrap();
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "collab.request".into()
            },
            NOW
        ),
        2
    );
    pump(&mut host, &clock, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .any(|request| request.provider == "opendesign-amr-go-1")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.provider == "opendesign-amr-go-2")
    );
    assert!(requests.iter().all(|request| request.model == MODEL));
    assert!(
        device.acts().is_empty(),
        "read-only roles never reach the device"
    );
    assert!(
        !host
            .bus()
            .snapshot(0)
            .iter()
            .any(|event| event.trigger == Some(summary) && event.kind == EventKind::RoundStarted)
    );
    let oversized = serde_json::json!({"report": "x".repeat(256 * 1024)});
    assert!(
        host.deliver_signal_with_payload("collab.approved", oversized, clock.now())
            .is_err(),
        "approval payloads over the kernel limit are rejected before dispatch"
    );

    assert_eq!(
        host.deliver_signal_with_payload(
            "collab.approved",
            serde_json::json!({
                "approval_id": "approval-42",
                "reports": ["navigation#1", "test-plan#1"],
            }),
            clock.now(),
        )
        .expect("bounded approval payload is accepted"),
        1
    );
    pump(&mut host, &clock, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .any(|request| request.provider == "opendesign-amr-pro")
    );
    let summary_request = requests
        .iter()
        .find(|request| request.provider == "opendesign-amr-pro")
        .expect("approval starts the summary route");
    let summary_input = serde_json::to_string(&summary_request.input)
        .expect("summary request input is serializable");
    assert!(
        summary_input.contains("approval-42") && summary_input.contains("navigation#1"),
        "approval payload must reach the signal-sourced summary block: {summary_input}"
    );
    let events = host.bus().snapshot(0);
    assert!(
        events
            .iter()
            .any(|event| event.trigger == Some(navigation)
                && event.kind == EventKind::RoundCommitted)
    );
    assert!(
        events.iter().any(
            |event| event.trigger == Some(test_plan) && event.kind == EventKind::RoundCommitted
        )
    );
    assert!(
        events
            .iter()
            .any(|event| event.trigger == Some(summary) && event.kind == EventKind::RoundCommitted)
    );
}

#[test]
fn cancellation_and_transport_failure_leave_terminal_audit_receipts() {
    let transport = ScriptedTransport::new(vec![
        vec![Step::Block],
        vec![Step::Event(TransportEvent::Failed {
            error: "fixture failure".into(),
        })],
    ]);
    let (mut host, clock, _device) = host(transport.clone());
    let rights = Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::INFERENCE;
    let _ = host
        .register(
            0,
            Ring::Reactor,
            rights,
            Arc::new(role_config(
                "opendesign-amr-go-1",
                "navigate",
                SourceKind::External,
                "navigation",
            )),
            NOW,
        )
        .unwrap();
    let failed = host
        .register(
            1,
            Ring::Reactor,
            rights,
            Arc::new(role_config(
                "opendesign-amr-go-2",
                "plan",
                SourceKind::External,
                "test-plan",
            )),
            NOW,
        )
        .unwrap();
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "collab.request".into()
            },
            NOW
        ),
        2
    );
    pump(&mut host, &clock, |host| {
        host.bus()
            .snapshot(0)
            .iter()
            .any(|event| event.trigger == Some(failed) && event.kind == EventKind::RoundAborted)
    });
    let failed_event = host
        .bus()
        .snapshot(0)
        .into_iter()
        .find(|event| event.trigger == Some(failed) && event.kind == EventKind::RoundAborted)
        .expect("the failed role has a terminal receipt");
    assert!(
        failed_event.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("transport failed")),
        "failure receipt names the provider failure: {:?}",
        failed_event.data
    );
    host.estop("operator cancelled collaboration run");
    pump(&mut host, &clock, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    let events = host.bus().snapshot(0);
    assert!(
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted)
    );
    assert!(
        events
            .iter()
            .any(|event| event.trigger == Some(failed) && event.kind == EventKind::RoundAborted)
    );
}
