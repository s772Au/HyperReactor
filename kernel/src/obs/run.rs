//! Run identity and provenance for one host process.
//!
//! A run is one launched `hr-host` process. Its id is generated at start, may
//! be supplied with `--run-id` to reproduce a record, and appears in the
//! manifest file and in `host.started` / `host.stopped`. The manifest holds
//! only build, configuration and clock facts; it never holds an environment
//! variable or a key.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

/// Largest accepted run id, in bytes.
pub const MAX_RUN_ID: usize = 128;

/// A fresh unique id for one started host.
///
/// Shape: `run-<unix milliseconds hex>-<pid hex>-<process-local counter hex>`.
/// The counter separates two hosts started in the same millisecond by one
/// process; the pid separates processes; the millisecond marks the start.
pub fn new_run_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let pid = std::process::id();
    let count = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    format!("run-{millis:x}-{pid:x}-{count:x}")
}

/// Whether a caller-supplied id is safe to put in a manifest and a log line.
pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_RUN_ID
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// FNV-1a over bytes. Used only for a reproducible file fingerprint, not as a
/// cryptographic digest.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Hex form of a fingerprint: sixteen lowercase digits, zero padded.
pub fn hex64(value: u64) -> String {
    format!("{value:016x}")
}

/// Compile-time features of this binary, sorted by name.
pub fn features() -> Vec<&'static str> {
    let mut names = Vec::new();
    if cfg!(feature = "browser-host") {
        names.push("browser-host");
    }
    if cfg!(feature = "sqlite") {
        names.push("sqlite");
    }
    if cfg!(feature = "ureq") {
        names.push("ureq");
    }
    names
}

/// The one clock domain every `at_us` and every `*_us` of this run belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClockDomain {
    /// Stable name of the domain; events from another run or domain must not
    /// be subtracted field by field.
    pub name: &'static str,
    pub unit: &'static str,
    /// What reading zero means.
    pub origin: &'static str,
    /// Value of `clock.start_us` the process started its monotonic clock at.
    pub start_us: u64,
    /// Wall clock at process start. For a human to find the run, never for
    /// subtraction against `at_us`.
    pub wall_epoch_ms_at_start: u64,
}

/// Provenance of one host process, written beside its event log as JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunManifest {
    pub run_id: String,
    pub pid: u32,
    pub host_version: &'static str,
    pub features: Vec<&'static str>,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub started_unix_ms: u64,
    pub clock: ClockDomain,
    pub config_path: String,
    pub config_fnv1a64: String,
    pub jsonl: Option<String>,
    pub panel: Option<String>,
    pub argv: Vec<String>,
}

impl RunManifest {
    /// Facts known before the device is started. `panel` and `jsonl` are
    /// attached by the caller once they are bound.
    pub fn new(
        run_id: String,
        start_us: u64,
        config_path: &Path,
        config_text: &str,
        argv: Vec<String>,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        Self {
            run_id,
            pid: std::process::id(),
            host_version: env!("CARGO_PKG_VERSION"),
            features: features(),
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            started_unix_ms: now,
            clock: ClockDomain {
                name: "host_monotonic_us",
                unit: "us",
                origin: "process_start_instant + clock.start_us",
                start_us,
                wall_epoch_ms_at_start: now,
            },
            config_path: config_path.display().to_string(),
            config_fnv1a64: hex64(fnv1a64(config_text.as_bytes())),
            jsonl: None,
            panel: None,
            argv,
        }
    }
}

/// Manifest path beside a JSONL log: `<jsonl>.manifest.json`.
pub fn manifest_path(jsonl: &Path) -> PathBuf {
    let mut name = jsonl.as_os_str().to_os_string();
    name.push(".manifest.json");
    PathBuf::from(name)
}

/// Write the manifest atomically, so a reader never sees half a document.
pub fn write_manifest(path: &Path, manifest: &RunManifest) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let pid = std::process::id();
    let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{pid}.{seq}.tmp"));
    let temporary = PathBuf::from(temporary);
    if let Err(error) = std::fs::write(&temporary, format!("{text}\n")) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_valid_and_distinct() {
        let a = new_run_id();
        let b = new_run_id();
        assert!(valid_run_id(&a), "{a}");
        assert!(valid_run_id(&b), "{b}");
        assert_ne!(a, b);
        assert!(a.starts_with("run-"));
    }

    #[test]
    fn invalid_ids_are_refused() {
        assert!(!valid_run_id(""));
        assert!(!valid_run_id("run 1"));
        assert!(!valid_run_id("run\n1"));
        assert!(!valid_run_id(&"x".repeat(MAX_RUN_ID + 1)));
        assert!(valid_run_id(&"x".repeat(MAX_RUN_ID)));
        assert!(valid_run_id("w0.1:rerun-01"));
    }

    #[test]
    fn fingerprint_is_stable_and_sensitive_to_a_byte() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(fnv1a64(b"abc"), fnv1a64(b"abd"));
        assert_eq!(hex64(fnv1a64(b"a")), "af63dc4c8601ec8c");
    }

    #[test]
    fn manifest_round_trips_and_carries_no_environment() {
        let manifest = RunManifest::new(
            "run-test-1".to_owned(),
            7,
            Path::new("config.json"),
            "{}",
            vec![
                "hr-host".to_owned(),
                "--config".to_owned(),
                "config.json".to_owned(),
            ],
        );
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(value["run_id"], "run-test-1");
        assert_eq!(value["clock"]["name"], "host_monotonic_us");
        assert_eq!(value["clock"]["start_us"], 7);
        assert_eq!(value["config_fnv1a64"], hex64(fnv1a64(b"{}")));
        assert!(value.get("env").is_none());
        assert_eq!(
            manifest_path(Path::new("a/events.jsonl")),
            Path::new("a/events.jsonl.manifest.json")
        );
    }

    #[test]
    fn manifest_is_written_beside_a_temporary_file_only_on_success() {
        let dir = std::env::temp_dir().join(format!("hrt-run-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl.manifest.json");
        let manifest = RunManifest::new("run-w".to_owned(), 0, Path::new("c"), "c", vec![]);
        write_manifest(&path, &manifest).unwrap();
        let back: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["run_id"], manifest.run_id);
        assert_eq!(back["config_fnv1a64"], manifest.config_fnv1a64);
        assert_eq!(back["clock"]["start_us"], 0);
        let mut leftover = path.as_os_str().to_os_string();
        leftover.push(".tmp");
        assert!(!Path::new(&leftover).exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_manifest_writes_leave_valid_json_and_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "hrt-run-manifest-concurrent-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl.manifest.json");
        let handles: Vec<_> = (0..8u64)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for iter in 0..10u64 {
                        let manifest = RunManifest::new(
                            format!("run-w{worker}-{iter}"),
                            worker * 100 + iter,
                            Path::new("c"),
                            "c",
                            vec![],
                        );
                        if let Err(error) = write_manifest(&path, &manifest) {
                            // Windows can transiently deny rename while another writer
                            // replaces the same destination; missing temp file means a race.
                            assert_ne!(
                                error.kind(),
                                std::io::ErrorKind::NotFound,
                                "temp file collided across writers: {error}"
                            );
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let back: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(back["run_id"].as_str().is_some_and(|id| id.starts_with("run-w")));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
