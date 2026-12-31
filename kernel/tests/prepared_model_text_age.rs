//! Direct prepared model-text offers must keep the same input-age contract as
//! ordinary Host assembly.

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        assembly::{PreparedBlock, PreparedSample},
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::EventBus,
    transport::testing::ScriptedTransport,
};
use std::sync::Arc;

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const START_US: u64 = 1_000_000;

fn observed_host(transport: ScriptedTransport) -> (Host, u64) {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device,
            output,
            model: Some(Arc::new(transport)),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(START_US)),
        },
    );
    let mut now = START_US;
    for _ in 0..2_000 {
        host.step(now);
        if host.scene().observed {
            return (host, now);
        }
        now = now.saturating_add(1_000);
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
    panic!("the test host did not observe its initial scene");
}

#[test]
fn direct_prepared_offer_refuses_audio_older_than_the_declared_block_age() {
    let transport = ScriptedTransport::new(Vec::new());
    let (mut host, now) = observed_host(transport.clone());
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec {
        channel: "voice".to_owned(),
    });
    trigger.target.kind = TargetKind::Llm;
    trigger.inference.protocol = Protocol::Functions;
    trigger.input.blocks = vec![BlockSpec {
        kind: BlockKind::Audio,
        source: Some("program:18446744073709551615.capture".to_owned()),
        max_age_ms: Some(1),
        ..Default::default()
    }];
    trigger.limits.max_fires = Some(1);
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    let target = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), now)
        .expect("the model target registers");
    let version = host
        .kernel()
        .config_version(target)
        .expect("the target has a configuration version");
    let block = PreparedBlock {
        feed: 0,
        sample: PreparedSample::Audio(vec!["data:audio/wav;base64,AA==".to_owned()]),
        prepared_us: now.saturating_sub(2_000),
        generation: host.scene().generation,
    };

    assert!(
        host.try_deliver_prepared_model_text(target, version, "voice", block, now)
            .is_none(),
        "a direct offer must apply the configured audio max_age_ms before admission"
    );
    assert!(
        transport.requests().is_empty(),
        "stale input sent no model request"
    );
}
