use hyperreactor_kernel::{
    Rights,
    contract::{
        TriggerConfig,
        config::{ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind},
    },
    host::config::SymbolConfig as HCfgSymbol,
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    transport::TransportEvent,
};
use serde_json::Value;

pub fn program_trigger(program: u64, function: &str, call_only: bool) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: "*".to_owned(),
    });
    if call_only {
        config.source.call_only = Some(true);
    }
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: program,
        version: None,
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(1000);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

pub fn limits() -> ProgramLimits {
    ProgramLimits {
        concurrency: std::num::NonZeroUsize::MAX,
        pending_per_trigger: std::num::NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

pub fn symbols_config(entries: Vec<(&str, &str, &str, Value)>) -> Vec<HCfgSymbol> {
    entries
        .into_iter()
        .map(|(name, code, label, action)| HCfgSymbol {
            name: name.to_owned(),
            code: code.to_owned(),
            label: label.to_owned(),
            action,
        })
        .collect()
}

pub fn done() -> TransportEvent {
    TransportEvent::Completed { usage: None }
}

pub fn args_done(call_id: &str, name: &str, arguments: Value) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
    }
}
