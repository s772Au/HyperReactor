use hyperreactor_kernel::contract::{
    TriggerConfig,
    config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind},
};

pub fn model_trigger(channel: &str, blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = blocks;
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

pub fn text_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        }],
    )
}
