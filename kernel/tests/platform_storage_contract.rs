//! Shared durable storage contract exercised on both Windows x64 and Linux x64.
//!
//! These paths are deliberately not ASCII-only or shell-friendly: an archive
//! and checkpoint under a directory containing spaces, `#`, `%` and Unicode
//! must open, write a revision, close, and reopen on either platform without
//! losing the stored revision. Platform-specific process tests live elsewhere.
#![cfg(feature = "sqlite")]

use hyperreactor_kernel::host::{
    Host, HostDeps, ManualClock,
    config::{ArchiveMode, CheckpointMode, HostConfig},
    testing::RecordingDevice,
};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NOW: u64 = 2_000_000;

fn temp_state_dir() -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hr 跨平台 storage #100% {}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp state directory");
    dir
}

fn durable_config(dir: &std::path::Path) -> HostConfig {
    let mut config = HostConfig::default();
    config.archive.mode = Some(ArchiveMode::Durable);
    config.archive.path = Some(dir.join("history db.sqlite").to_string_lossy().into_owned());
    config.checkpoint.mode = CheckpointMode::Durable;
    config.checkpoint.path = Some(dir.join("state 状态.json").to_string_lossy().into_owned());
    config
}

fn open(config: &HostConfig) -> Host {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = Arc::new(ManualClock::new(NOW));
    Host::try_new(config.clone(), deps).expect("open durable host at a special-character path")
}

#[test]
fn durable_archive_and_checkpoint_reopen_under_a_special_character_path() {
    let dir = temp_state_dir();
    let config = durable_config(&dir);
    let mut host = open(&config);
    assert!(host.archive().is_wired(), "durable archive must be wired");
    let first_revision = host.checkpoint_now().expect("first checkpoint");
    host.shutdown();
    drop(host);
    assert!(
        dir.join("history db.sqlite").is_file(),
        "archive file exists"
    );
    assert!(
        dir.join("state 状态.json").is_file(),
        "checkpoint file exists"
    );

    let mut reopened = open(&config);
    let restored = reopened
        .recovery_report()
        .expect("recovered checkpoint report");
    assert!(
        restored.revision >= first_revision,
        "restored revision {} should not precede stored revision {first_revision}",
        restored.revision
    );
    let second_revision = reopened.checkpoint_now().expect("checkpoint after reopen");
    assert!(
        second_revision > first_revision,
        "revision must advance after reopening: {second_revision} vs {first_revision}"
    );
    reopened.shutdown();
    drop(reopened);
    // Give the SQLite sidecar writers on either platform a chance to release
    // handles before removal; the assertions above already proved the reopen.
    std::thread::sleep(Duration::from_millis(50));
    let _ = std::fs::remove_dir_all(&dir);
}
