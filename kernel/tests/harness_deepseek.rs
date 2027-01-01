//! Configuration-level proof for the bounded DeepSeek Harness design role.
//!
//! This test deliberately never opens a network transport. It proves that the
//! checked-in role uses the formal `hr-host` configuration path, names the
//! official DeepSeek provider through key indirection, and has no execution or
//! management surface that would turn a design proposal into a side effect.

use hyperreactor_kernel::host::config::{HostConfig, KeySource, ResolvedModel};
use serde_json::Value;
use std::{fs, path::PathBuf};

fn example() -> (HostConfig, Value) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("docs")
        .join("examples")
        .join("deepseek-harness-agent.json");
    let text = fs::read_to_string(root).expect("DeepSeek Harness example exists");
    let value: Value = serde_json::from_str(&text).expect("DeepSeek Harness example is JSON");
    let config = HostConfig::from_json_str(&text).expect("DeepSeek Harness example has valid shape");
    (config, value)
}

#[test]
fn deepseek_design_role_resolves_without_network() {
    let (config, value) = example();
    let resolved = config.resolve(0).expect("the bounded design role resolves");
    let Some(ResolvedModel::Http { provider, model, key, .. }) = resolved.model else {
        panic!("the role must use an HTTP model");
    };
    assert_eq!(provider.name, "deepseek-official");
    assert_eq!(provider.endpoint, "https://api.deepseek.com/responses");
    assert_eq!(model, "deepseek-chat");
    assert_eq!(key, KeySource::Env("HRT_DEEPSEEK_API_KEY".into()));
    assert_eq!(resolved.triggers.len(), 1);
    let trigger = &resolved.triggers[0];
    assert_eq!(trigger.id, "T1");
    assert_eq!(trigger.config.identity.owner, "deepseek-harness-design");
    assert_eq!(trigger.config.source.kind, hyperreactor_kernel::contract::config::SourceKind::Periodic);
    assert_eq!(trigger.config.source.first_ms, Some(1000));
    assert_eq!(trigger.config.limits.budget.rpm_class, hyperreactor_kernel::contract::config::RpmClass::Reserved);
    assert!(!trigger.management);
    assert!(!trigger.rights.contains(hyperreactor_kernel::Rights::RUN));
    assert!(!trigger.rights.contains(hyperreactor_kernel::Rights::REVOKE));
    assert!(!trigger.rights.contains(hyperreactor_kernel::Rights::VIEW));
    assert!(trigger.config.output.free_text);
    assert!(trigger.config.output.actions.is_empty());
    assert!(trigger.config.output.macros.is_empty());
    assert_eq!(value["model"]["key_env"], "HRT_DEEPSEEK_API_KEY");
}

#[test]
fn deepseek_design_role_does_not_enable_unsafe_tools() {
    let (_, value) = example();
    let trigger = &value["triggers"][0];
    assert_eq!(trigger.get("management"), None);
    assert_eq!(trigger["input"]["tools"]["core"], false);
    assert!(trigger["input"]["tools"]["tail"].as_array().unwrap().is_empty());
    for right in trigger["rights"].as_array().unwrap() {
        assert!(!matches!(right.as_str(), Some("run" | "revoke" | "renew" | "hid" | "tts" | "hud" | "virtual")));
    }
}

#[test]
fn a1_candidate_keeps_the_same_boundary_with_a_shorter_prompt() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("docs")
        .join("examples");
    let baseline = fs::read_to_string(root.join("deepseek-harness-agent.json")).unwrap();
    let candidate = fs::read_to_string(root.join("deepseek-harness-agent-a1-candidate.json")).unwrap();
    let config = HostConfig::from_json_str(&candidate).expect("A1 candidate has valid shape");
    let resolved = config.resolve(0).expect("A1 candidate resolves without network");
    let trigger = &resolved.triggers[0];
    assert!(!trigger.management);
    assert!(trigger.config.output.actions.is_empty());
    assert_eq!(trigger.config.input.blocks.len(), 1);
    assert!(candidate.len() < baseline.len());
}
