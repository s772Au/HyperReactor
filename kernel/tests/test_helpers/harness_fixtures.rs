use hyperreactor_kernel::{
    Handle, Kernel, Turn,
    admission::Limits,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, SourceKind},
    },
    harness::Harness,
    triggers::Event,
};

pub fn kernel() -> Kernel {
    Kernel::with_limits(
        12,
        Limits {
            base_rpm: 600,
            hard_rpm: 600,
            voice_rpm: 0,
            concurrency: 8,
            voice_slots: 0,
        },
    )
    .expect("valid limits")
}

pub fn instance(channel: &str, prompt: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: prompt.to_string(),
        ..Default::default()
    }];
    c
}

/// One round of a contract instance on its own channel.
pub fn turn_of(h: &mut Harness, who: Handle, channel: &str, now: u64) -> Turn {
    h.kernel_mut()
        .trigger(
            who,
            Event::ExternalChannel {
                channel: channel.to_string(),
            },
            now,
            || true,
        )
        .expect("the round starts")
}
