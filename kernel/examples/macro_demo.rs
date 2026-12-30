//! Complete public Host API example: publish one approved click macro, grant it
//! to a direct macro Trigger, deliver an external event, step the Host and read
//! the resulting events/device act. No model key, browser or network is used.
//!
//! Run from the repository root:
//!   cargo run --locked --offline --all-features --manifest-path kernel/Cargo.toml --example macro_demo
use hyperreactor_kernel::{
    contract::perm::Level,
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, Resolved},
        program::ProgramRegistry,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    macros::{MacroDef, Principal},
    security::{Mode, Policy, Rule},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const NOW: u64 = 1_000_000;
const MS: u64 = 1_000;

fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        policy.set(rule, Mode::Off);
    }
    policy
}
fn all_rights() -> Value {
    json!(["fire", "renew", "commit", "inference", "hid", "tts", "hud", "view", "signal", "run", "condition", "frequency", "message", "capture"])
}
fn direct_trigger(channel: &str, id: u64, version: u64) -> Value {
    json!({
        "ring": "reactor", "owner": "T1", "rights": all_rights(),
        "source": {"kind": "external", "external": {"channel": channel}},
        "limits": {"max_fires": 1, "expires_at_us": 60_000_000_000u64},
        "target": {"kind": "macro", "macro": {"id": id, "version": version}},
        "lifecycle": {"renew_mode": "once"}
    })
}
fn click_def(id: &str, version: u32, x: i64, y: i64) -> Value {
    json!({
        "id": id, "version": version, "name": "click7", "description": "public runbook click macro",
        "owner": "T1", "ring": "supervisor", "params": [], "returns": "bool",
        "steps": [
            {"id": "c", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": x, "y": y}, "resources": ["hid"], "high_risk": false}},
            {"id": "done", "after": ["c"], "rights": [], "body": {"kind": "return", "value": true}}
        ],
        "effects": {"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false},
        "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
        "budget": {"max_model_rounds": 2, "max_program_calls": 2, "max_effects": 2, "max_wall_ms": 5000, "max_steps": 8},
        "lifetime": {}, "required_rights": ["hid"]
    })
}

fn main() {
    let text = json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 16},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "triggers": [direct_trigger("r2", 7, 1)]
    }).to_string();
    let (mut config, resolved): (HostConfig, Resolved) = HostConfig::check(&text, NOW)
        .unwrap_or_else(|errors| panic!("configuration refused: {errors:#?}"));
    config.security.policy = open_policy();
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut deps = HostDeps::new(device.clone());
    deps.output = Arc::new(RecordingOutput::new());
    deps.programs = ProgramRegistry::new();
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut host = Host::new(config, deps);
    let mut now = NOW;

    for trigger in &resolved.triggers {
        let handle = host.register(trigger.slot, trigger.ring, trigger.rights, trigger.config.clone(), now)
            .unwrap_or_else(|error| panic!("register {}: {error:?}", trigger.id));
        eprintln!("registered direct macro Trigger {} as {:?}", trigger.id, handle);
    }
    for trigger in &resolved.triggers {
        for grant in &trigger.grants {
            let holder = host.harness().resolve(&grant.holder).expect("grant holder");
            let target = host.harness().resolve(&grant.target).expect("grant target");
            host.allow_root(holder, target, &grant.op).expect("apply root grant");
        }
    }
    let target_handle = host.harness().resolve("T1").expect("registered T1");
    for _ in 0..2000 {
        host.step(now);
        now += MS;
        if host.scene().observed { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(host.scene().observed, "recording scene observed");

    // Parse a real MacroDef, publish it as approved, then grant live USE to T1.
    let parsed: MacroDef = serde_json::from_value(click_def("7", 1, 120, 80)).expect("valid MacroDef");
    host.macro_runner_mut().publish_approved(parsed, now).expect("publish approved macro 7 v1");
    let principal = Principal::Trigger(target_handle);
    host.macro_runner_mut()
        .grant(None, principal, "7", 1, Level::Use, now)
        .expect("grant live use to direct Trigger");

    // Deliver at the same instant the following steps use: the Host records
    // the delivery time as its current clock, so stepping an earlier instant
    // would move the host clock backwards and stall the macro round.
    let delivered = host.deliver(Event::ExternalChannel { channel: "r2".into() }, now);
    assert_eq!(delivered, 1, "external channel delivered");
    let mut finished = false;
    for _ in 0..4000 {
        host.step(now);
        now += MS;
        if host.bus().snapshot(0).iter().any(|e| e.kind.as_str() == "macro.finished") && host.rounds().is_empty() {
            finished = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(finished, "macro invocation finished and round drained");

    let events = host.bus().snapshot(0);
    for kind in ["effect.applied", "round.started", "macro.invoked", "macro.step", "macro.finished", "round.finished", "round.aborted"] {
        let list: Vec<_> = events.iter().filter(|e| e.kind.as_str() == kind).collect();
        println!("{kind}: {}", list.len());
        for event in list {
            if kind == "macro.finished" || kind == "effect.applied" || kind == "round.aborted" {
                println!("  round={:?} data={}", event.round, event.data);
            }
        }
    }
    let finished_event = events.iter().find(|e| e.kind.as_str() == "macro.finished").expect("macro.finished event");
    println!("device acts: {:?}", device.acts().iter().map(|a| format!("{a:?}")).collect::<Vec<_>>());
    assert_eq!(finished_event.data["kind"], "returned", "macro returned: {}", finished_event.data);
    assert_eq!(device.acts().len(), 1, "one real click reached the recording device");
    assert!(events.iter().any(|e| e.kind.as_str() == "round.finished"), "direct macro round finished");
    println!("macro_demo: OK — published 7 v1, granted Principal::Trigger(T1), invoked directly, applied one click.");
}
