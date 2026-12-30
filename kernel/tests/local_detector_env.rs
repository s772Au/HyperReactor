//! Child-environment isolation test for the local detector bridge.
//!
//! This integration target deliberately contains ONE test. Process-wide env
//! mutation is safe here because Cargo runs each integration target in its own
//! process and no other test shares this process; other targets (for example
//! local_detector_bridge) are separate processes and need no --test-threads=1.
//! Please keep this file single-test if adding cases.

use hyperreactor_kernel::local_detector::{DetectorConfig, DetectorWorker};
use std::path::{Path, PathBuf};

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}

fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_DETECTOR_PYTHON").unwrap_or_else(|| "python".into())
}

fn unique_temp_path(tag: &str, ext: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.{ext}", std::process::id()))
}

#[test]
fn detector_child_environment_is_scrubbed_but_keeps_runtime_cuda_and_torch_vars() {
    let dump = unique_temp_path("hr-local-detector-env-dump", "json");
    let _ = std::fs::remove_file(&dump);
    let fake = repo_path("tools/local_detector/fake_detector_worker.py");
    let dummy_weights = repo_path("tools/local_detector/model-manifest.json");

    let torch_home = unique_temp_path("hr-local-detector-torch-home", "dir");
    let cuda_visible = "0";
    let cuda_path_v = r"C:\CUDA\v12.6";
    let canaries: Vec<(&str, &str)> = vec![
        (
            "HR_LOCAL_DETECTOR_TEST_SECRET_CANARY",
            "should-never-reach-the-child",
        ),
        ("DEEPSEEK_API_KEY", "sk-detector-canary"),
        ("OPENAI_API_KEY", "sk-detector-canary"),
        ("HF_TOKEN", "hf-detector-canary"),
        ("HTTP_PROXY", "http://detector:canary@proxy.invalid"),
        ("PYTHONPATH", r"C:\attacker-pythonpath"),
        ("PYTHONSTARTUP", r"C:\attacker-startup.py"),
        ("PYTHONHOME", r"C:\attacker-python-home"),
        ("PYTHONUSERBASE", r"C:\attacker-site"),
        ("PYTHONIOENCODING", "evil-encoding"),
        ("PYTHONUTF8", "0"),
        ("TORCH_HOME", torch_home.to_str().unwrap()),
        ("CUDA_VISIBLE_DEVICES", cuda_visible),
        ("CUDA_PATH_V12_6", cuda_path_v),
    ];
    let previous: Vec<(&str, Option<std::ffi::OsString>)> = canaries
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    // SAFETY: this integration target contains exactly one #[test], so Cargo
    // runs it in its own process with no concurrent test thread observing these
    // temporary process-wide variables. Other integration targets are separate
    // processes. The bridge scrubs forbidden names and copies allowlisted ones
    // before spawning the worker; previous values are restored immediately
    // after spawn returns (before any assertion can panic).
    unsafe {
        for (key, value) in &canaries {
            std::env::set_var(key, value);
        }
    }
    let mut config = DetectorConfig::new(fake, dummy_weights)
        .python_program(python_program())
        .with_timeouts_ms(10_000, 15_000);
    config.extra_args = vec!["--dump-env".to_owned(), dump.to_str().unwrap().to_owned()];
    let spawned = DetectorWorker::spawn(config, None);
    unsafe {
        for (key, value) in &previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
    let worker = match spawned {
        Ok(worker) => worker,
        Err(error) => panic!("fake worker with env dump did not start: {error:?}"),
    };
    let raw = std::fs::read(&dump).expect("fake worker wrote the env-name dump before ready");
    let names: Vec<String> = serde_json::from_slice(&raw).expect("env dump is a JSON name list");
    let has = |name: &str| names.iter().any(|listed| listed.eq_ignore_ascii_case(name));
    assert!(
        has("PATH"),
        "PATH is kept for executable/DLL lookup: {names:?}"
    );
    if cfg!(windows) {
        assert!(has("SYSTEMROOT"), "Windows SYSTEMROOT is kept: {names:?}");
        assert!(
            has("TEMP") && has("TMP"),
            "Windows temp dirs are kept: {names:?}"
        );
    }
    assert!(
        has("TORCH_HOME"),
        "allowlisted TORCH_HOME cache knob is inherited: {names:?}"
    );
    assert!(
        has("CUDA_VISIBLE_DEVICES"),
        "allowlisted GPU selection knob is inherited: {names:?}"
    );
    assert!(
        has("CUDA_PATH_V12_6"),
        "CUDA_PATH_V* variant is inherited: {names:?}"
    );
    assert!(
        has("PYTHONIOENCODING") && has("PYTHONUTF8"),
        "fixed UTF-8 Python settings are present"
    );
    // The parent values are replaced by the bridge's fixed ones, never copied.
    let names_upper: Vec<String> = names.iter().map(|name| name.to_ascii_uppercase()).collect();
    assert_eq!(
        names_upper
            .iter()
            .filter(|name| name.as_str() == "PYTHONIOENCODING")
            .count(),
        1,
        "exactly one PYTHONIOENCODING entry is present"
    );
    assert_eq!(
        names_upper
            .iter()
            .filter(|name| name.as_str() == "PYTHONUTF8")
            .count(),
        1,
        "exactly one PYTHONUTF8 entry is present"
    );
    for forbidden in [
        "HR_LOCAL_DETECTOR_TEST_SECRET_CANARY",
        "DEEPSEEK_API_KEY",
        "OPENAI_API_KEY",
        "HF_TOKEN",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "PYTHONHOME",
        "PYTHONUSERBASE",
        "CARGO_MANIFEST_DIR",
        "CARGO_PKG_NAME",
        "RUSTUP_HOME",
    ] {
        assert!(
            !has(forbidden),
            "child environment must not contain {forbidden}: {names:?}"
        );
    }
    drop(worker);
    let _ = std::fs::remove_file(&dump);
}
