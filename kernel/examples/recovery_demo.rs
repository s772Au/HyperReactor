//! Create a durable in-flight checkpoint by embedding the public Host API,
//! then print the real hr-host commands that recover it.
//!
//! Run from the repository root:
//!   cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --example recovery_demo -- target/recovery-demo
//! Then follow the printed hr-host --config ... --recovery-check commands.
use hyperreactor_kernel::{
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    security::{Mode, Policy, Rule},
    transport::testing::ScriptedTransport,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

const NOW: u64 = 1_000_000;

fn open_policy() -> Policy {
    let mut p = Policy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        p.set(rule, Mode::Off);
    }
    p
}

fn usage() -> ! {
    eprintln!("usage: recovery_demo <state-dir>");
    std::process::exit(2);
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let arg = args.next().unwrap_or_else(|| usage());
    if args.next().is_some() {
        usage();
    }
    let arg = PathBuf::from(arg);
    let root = if arg.is_absolute() {
        arg
    } else {
        std::env::current_dir().expect("current directory").join(&arg)
    };
    if root.join("host.json").exists() {
        eprintln!("recovery_demo: {} already contains host.json; choose a fresh directory or remove it first", root.display());
        std::process::exit(2);
    }
    std::fs::create_dir_all(root.join("browser")).expect("create state directory");
    std::fs::write(root.join("page.html"), "<html><body>recovery demo</body></html>").expect("write page");
    std::fs::write(root.join("browser/adapter.mjs"), "// recovery-check uses its deterministic recording device, not this adapter\n").expect("write adapter marker");
    std::fs::write(root.join("model.json"), r#"{"scripts":[[{"type":"completed"}]]}"#).expect("write model script");
    let path = |name: &str| root.join(name).to_string_lossy().replace('\\', "/");
    let host_json = json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 12},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": path("model.json")},
        "archive": {"mode": "durable", "path": path("archive.sqlite")},
        "checkpoint": {"mode": "durable", "path": path("state.json"), "fsync": "FULL"},
        "recovery": {"on_restart": "pause"},
        "triggers": [{
            "slot": 0, "ring": "system", "owner": "host", "clearance": 2,
            "content_classes": ["security", "privacy"],
            "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
            "root_grants": [
                {"holder": "self", "target": "self", "right": "read"},
                {"holder": "self", "target": "self", "right": "new"},
                {"holder": "self", "target": "self", "right": "renew"}
            ],
            "source": {"kind": "external", "external": {"channel": "op"}},
            "limits": {"max_fires": 20, "expires_at_us": 99_000_000_000_000u64},
            "target": {"kind": "llm"},
            "inference": {"protocol": "functions"},
            "input": {"blocks": [{"kind": "text", "text": "recovery demo operator"}]},
            "lifecycle": {"renew_mode": "auto"}
        }]
    });
    let text = serde_json::to_string_pretty(&host_json).expect("serialize config");
    std::fs::write(root.join("host.json"), &text).expect("write host.json");

    // Embedding path: config check -> Host::try_new -> register/restore planned
    // definitions -> explicit checkpoint_now(). No browser or provider is launched.
    let (mut config, resolved) = HostConfig::check(&text, NOW).expect("formal host config");
    config.security.policy = open_policy();
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/recovery-demo", 1, 1))));
    deps.output = Arc::new(RecordingOutput::new());
    deps.model = Some(Arc::new(ScriptedTransport::new(Vec::new())));
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut host = Host::try_new(config, deps).expect("durable Host::try_new");
    for trigger in &resolved.triggers {
        host.register_planned(trigger, NOW).expect("register planned Trigger");
    }
    for trigger in &resolved.triggers {
        for grant in &trigger.grants {
            let holder = host.harness().resolve(&grant.holder).expect("grant holder");
            let target = host.harness().resolve(&grant.target).expect("grant target");
            host.allow_root(holder, target, &grant.op).expect("apply planned root grant");
        }
    }
    let t1 = host.harness().resolve("T1").expect("planned static T1");
    let revision = host.checkpoint_now().expect("explicit durable checkpoint_now");
    let state = host.kernel().state(t1).expect("T1 state").status();
    println!("recovery_demo: wrote {} revision {revision}; T1 status at save: {state:?}", root.display());
    drop(host);
    println!("recovery_demo: checkpoint written by embedded Host API; no browser/model was launched.");
    println!("Next (real hr-host CLI; exit 0 prints an hr-host: recovery JSON line):");
    let config = root.join("host.json");
    println!("  cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --bin hr-host -- --config \"{}\" --recovery-check", config.display());
    println!("  cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --bin hr-host -- --config \"{}\" --recovery-check --recovery-resume", config.display());
}
