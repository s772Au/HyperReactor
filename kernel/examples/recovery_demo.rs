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
use std::{ffi::OsString, path::PathBuf, sync::Arc};

const NOW: u64 = 1_000_000;

fn open_policy() -> Policy {
    let mut p = Policy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        p.set(rule, Mode::Off);
    }
    p
}

fn state_dir(args: &[OsString]) -> Result<PathBuf, &'static str> {
    let [dir] = args else { return Err("expected one state directory") };
    if dir.is_empty() {
        return Err("empty state directory");
    }
    // The host stores these paths in JSON. A lossy conversion could write
    // the archive and checkpoint to a different directory on Unix.
    let root = std::path::absolute(dir).map_err(|_| "cannot resolve the state directory")?;
    if root.to_str().is_none() {
        return Err("the absolute state directory must be UTF-8 for host.json");
    }
    Ok(root)
}

fn quote_path(path: &str) -> String {
    // Single-quoted arguments for PowerShell on Windows and POSIX shells on Unix.
    let escape = if cfg!(windows) { "''" } else { "'\\''" };
    format!("'{}'", path.replace('\'', escape))
}

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let root = state_dir(&args).unwrap_or_else(|error| {
        eprintln!("recovery_demo: {error}");
        eprintln!("usage: recovery_demo <state-dir>");
        std::process::exit(2);
    });
    if root.join("host.json").exists() {
        eprintln!("recovery_demo: {} already contains host.json; choose a fresh directory or remove it first", root.display());
        std::process::exit(2);
    }
    std::fs::create_dir_all(root.join("browser"))?;
    std::fs::write(root.join("page.html"), "<html><body>recovery demo</body></html>")?;
    std::fs::write(root.join("browser/adapter.mjs"), "// recovery-check uses its deterministic recording device, not this adapter\n")?;
    std::fs::write(root.join("model.json"), r#"{"scripts":[[{"type":"completed"}]]}"#)?;
    let path = |name: &str| {
        let file = root.join(name);
        let text = file.to_str().expect("validated state directory and ASCII file name");
        if cfg!(windows) { text.replace('\\', "/") } else { text.to_owned() }
    };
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
    std::fs::write(root.join("host.json"), &text)?;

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
    let config = quote_path(&path("host.json"));
    for suffix in ["", " --recovery-resume"] {
        println!("  cargo run --locked --offline --release --all-features --manifest-path kernel/Cargo.toml --bin hr-host -- --config {config} --recovery-check{suffix}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_single_nonempty_directory() {
        assert!(state_dir(&[]).is_err());
        assert!(state_dir(&["".into()]).is_err());
        assert!(state_dir(&["one".into(), "two".into()]).is_err());
        assert!(state_dir(&["a b".into()]).unwrap().ends_with("a b"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_lossy_json_paths_and_quotes_literal_unix_names() {
        use std::os::unix::ffi::OsStringExt;
        assert!(state_dir(&[OsString::from_vec(b"state-\xff".to_vec())]).is_err());
        assert_eq!(quote_path(r"a\b it's/host.json"), r"'a\b it'\''s/host.json'");
    }
}
