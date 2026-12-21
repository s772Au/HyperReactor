
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{ActOp, DeviceRequest},
    contract::{
        Status, TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, RenewMode, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind},
    security::{Mode, Policy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 2_000_000;

pub fn test_policy() -> Policy {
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

pub fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

pub fn completed() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

pub fn model_config(
    ring: hyperreactor_kernel::contract::config::Ring,
    tail: &[&str],
    free_text: bool,
    renew_mode: RenewMode,
) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.identity.ring = ring;
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "*".into() });
    c.target.kind = TargetKind::Llm;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    c.input.tools.core = true;
    c.input.tools.tail = tail.iter().map(|s| (*s).to_owned()).collect();
    c.output.free_text = free_text;
    c.limits.max_fires = Some(50);
    c.limits.expires_at_us = Some(20_000_000);
    c.lifecycle.renew_mode = renew_mode;
    c
}

pub const ALL_TAIL: &[&str] = &[
    "click", "dbl_click", "type", "press", "hold_key", "key_up", "hold_button",
    "move", "scroll", "hover", "focus", "virtual_click", "speak", "display",
    "announce", "capture", "scroll_at",
];

pub struct Rig {
    pub host: Host,
    pub device: Arc<RecordingDevice>,
    pub output: Arc<RecordingOutput>,
    pub transport: Arc<ScriptedTransport>,
    pub caller: hyperreactor_kernel::Handle,
    pub now: u64,
}

impl Rig {
    pub fn new(
        ring: Ring,
        tail: &[&str],
        free_text: bool,
        scripts: Vec<Vec<Step>>,
        programs: hyperreactor_kernel::host::program::ProgramRegistry,
    ) -> Self {
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        config.tools.enabled = true;
        config.security.policy = test_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = Arc::new(ScriptedTransport::new(scripts));
        let mut host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output: output.clone(),
                model: Some(transport.clone()),
                bus: EventBus::default(),
                programs,
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        let mut now = NOW;
        for _ in 0..2000 {
            if host.scene().observed {
                break;
            }
            host.step(now);
            now += 1_000;
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(host.scene().observed, "the host observed the scene");
        let contract_ring = match ring {
            Ring::System => hyperreactor_kernel::contract::config::Ring::System,
            Ring::Supervisor => hyperreactor_kernel::contract::config::Ring::Supervisor,
            Ring::Reactor => hyperreactor_kernel::contract::config::Ring::Reactor,
        };
        let caller = host
            .register(
                0,
                ring,
                Rights::ALL,
                Arc::new(model_config(contract_ring, tail, free_text, RenewMode::Auto)),
                now,
            )
            .expect("caller registered");
        Self {
            host,
            device,
            output,
            transport,
            caller,
            now,
        }
    }

    pub fn deliver(&mut self) {
        assert!(self.host.deliver(Event::External, self.now) >= 1);
    }

    pub fn drive_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4000 {
            self.now += 1_000;
            let now = self.now;
            self.host.step(now);
            if done(self) && self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        false
    }

    pub fn fire_and_settle(&mut self) {
        self.deliver();
        assert!(self.drive_until(|rig| {
            !rig.transport.requests().is_empty()
        }), "the round did not run");
    }

    pub fn refused(&self) -> usize {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::Other("intent.refused".to_owned()))
            .count()
    }

    pub fn round_committed(&self) -> usize {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::RoundCommitted)
            .count()
    }

    pub fn capture_requests(&self) -> usize {
        self.device
            .requests()
            .into_iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
            .count()
    }
}

fn contract_ring(ring: Ring) -> hyperreactor_kernel::contract::config::Ring {
    match ring {
        Ring::System => hyperreactor_kernel::contract::config::Ring::System,
        Ring::Supervisor => hyperreactor_kernel::contract::config::Ring::Supervisor,
        Ring::Reactor => hyperreactor_kernel::contract::config::Ring::Reactor,
    }
}
