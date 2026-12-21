//! W2.3 host-level lifecycle check: a silent normal round runs its Grace round
//! without any external wake, and the second silence ends the source.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, RenewMode, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::EventBus,
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use std::sync::Arc;

const NOW: u64 = 1_000_000;

#[test]
fn w2_3_one_silent_instance_runs_its_grace_round_without_external_wake() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let round = vec![
        Step::Event(TransportEvent::Completed { usage: None }),
    ];
    let transport = ScriptedTransport::new(vec![round.clone(), round]);
    let mut host = Host::new(
        HostConfig::default(),
        HostDeps {
            device,
            output,
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "*".into() });
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".into(), "speak".into()];
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(20_000_000);
    config.lifecycle.renew_mode = RenewMode::Explicit;
    let h = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    host.deliver(Event::External, NOW);
    let mut now = NOW;
    for _ in 0..2000 {
        host.step(now);
        now += 1_000;
        if transport.requests().len() >= 2
            && host.rounds().is_empty()
            && host.llm_rounds().is_empty()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        transport.requests().len(),
        2,
        "one normal round plus exactly one Grace round with no external wake"
    );
    assert_eq!(host.model_counters(), (2, 2));
    assert!(!host.kernel().permits(h, Rights::FIRE), "grace silence ended the source");
    assert!(host.kernel().state(h).is_none());
    for _ in 0..20 {
        host.step(now);
        now += 1_000;
    }
    assert_eq!(transport.requests().len(), 2);
}
