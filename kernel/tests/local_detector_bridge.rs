//! Deterministic black-box boundary tests for the independent local detector
//! bridge (stage 2).
//!
//! Every test except the optional ignored GPU target uses the real Python
//! process tools/local_detector/fake_detector_worker.py over stdio. The fake is
//! pure stdlib, never reads weights, never imports torch and never touches a
//! GPU, so these tests need no GPU, network or model checkpoint. Host / Trigger
//! wiring is intentionally absent; this file only exercises the thin bridge.
//!
//! Child-environment scrubbing is covered by the separate single-test
//! local_detector_env target. This binary contains no process-wide env mutation
//! and is safe to run with Cargo's default parallel test threads.

use hyperreactor_kernel::local_detector::{
    DetectorConfig, DetectorError, DetectorFrame, DetectorOutcome, DetectorRequest, DetectorWorker,
    MAX_FRAME_BYTES_LIMIT, wall_clock_ms,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}

fn fake_worker() -> PathBuf {
    repo_path("tools/local_detector/fake_detector_worker.py")
}

/// The fake ignores --weights. Point it at a small tracked manifest file so no
/// test ever needs (or points at) a real checkpoint or an unrelated path.
fn dummy_weights() -> PathBuf {
    repo_path("tools/local_detector/model-manifest.json")
}

fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_DETECTOR_PYTHON").unwrap_or_else(|| "python".into())
}

fn fake_config(extra: &[&str]) -> DetectorConfig {
    let mut config = DetectorConfig::new(fake_worker(), dummy_weights())
        .python_program(python_program())
        .with_timeouts_ms(15_000, 20_000);
    config.extra_args = extra.iter().map(|arg| (*arg).to_owned()).collect();
    config
}

fn config_with_extra(extra: &[&str]) -> DetectorConfig {
    let mut config = fake_config(&[]);
    config.extra_args = extra.iter().map(|arg| (*arg).to_owned()).collect();
    config
}

fn small_pixels(width: u32, height: u32, seed: u8) -> Vec<u8> {
    vec![seed; (width as usize) * (height as usize) * 4]
}

fn unique_temp_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.json", std::process::id()))
}

/// Poll the fake's append-only lifecycle log until an event kind appears.
fn wait_for_lifecycle_event(path: &Path, wanted: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(event) = lifecycle_events(path)
            .into_iter()
            .find(|event| event["event"] == wanted)
        {
            return event;
        }
        if Instant::now() >= deadline {
            panic!(
                "lifecycle event {wanted:?} did not appear within {timeout:?}: {:?}",
                lifecycle_events(path)
            );
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Current-process working set (Windows). None on other platforms or if the
/// query fails, so the flood test still asserts its behavioural invariants.
#[cfg(windows)]
fn working_set_bytes() -> Option<usize> {
    use std::ffi::c_void;
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        None
    } else {
        Some(counters.working_set_size)
    }
}

#[cfg(not(windows))]
fn working_set_bytes() -> Option<usize> {
    None
}

fn lifecycle_events(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("lifecycle line {line:?}: {error}"))
        })
        .collect()
}

/// Assert exactly one process announced ready, handled exactly the listed
/// detect requests in order, and never emitted an event from another pid.
fn assert_one_ready_and_detects(events: &[Value], request_ids: &[&str]) -> u64 {
    let ready: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "ready")
        .collect();
    assert_eq!(
        ready.len(),
        1,
        "exactly one worker start (events: {events:?})"
    );
    let pid = ready[0]["pid"]
        .as_u64()
        .expect("ready event carries worker pid");
    let observed: Vec<&str> = events
        .iter()
        .filter(|event| event["event"] == "detect")
        .map(|event| {
            event["request_id"]
                .as_str()
                .expect("detect event carries request_id")
        })
        .collect();
    assert_eq!(
        observed, request_ids,
        "only dispatched requests reached the worker (events: {events:?})"
    );
    for event in events {
        assert_eq!(
            event["pid"].as_u64(),
            Some(pid),
            "every lifecycle event belongs to the same child: {events:?}"
        );
    }
    assert_eq!(
        events.len(),
        1 + request_ids.len(),
        "unexpected lifecycle event (events: {events:?})"
    );
    pid
}

fn request<'a>(
    request_id: &'a str,
    generation: u64,
    expires_at_ms: u64,
    rgba: &'a [u8],
    width: u32,
    height: u32,
) -> DetectorRequest<'a> {
    DetectorRequest {
        request_id,
        generation,
        expires_at_ms,
        frame: DetectorFrame {
            width,
            height,
            rgba,
        },
    }
}

fn assert_invalid_request(worker: &mut DetectorWorker, request: &DetectorRequest<'_>, label: &str) {
    match worker.detect(request, None) {
        Ok(outcome) => panic!("{label}: invalid request must not be dispatched, got {outcome:?}"),
        Err(error) => {
            assert_eq!(error.code(), "invalid_request", "{label}: {error:?}");
            assert!(
                matches!(error, DetectorError::InvalidRequest(_)),
                "{label}: expected InvalidRequest, got {error:?}"
            );
            assert!(!error.message().is_empty(), "{label}: message present");
        }
    }
}

/// Run one fake worker whose response is tampered by --anomaly KIND: the
/// request must fail with invalid_worker_response and poison the same handle.
fn assert_anomaly_poisons(kind: &str) {
    let config = config_with_extra(&["--anomaly", kind]);
    let mut worker = match DetectorWorker::spawn(config, None) {
        Ok(worker) => worker,
        Err(error) => panic!("fake worker for anomaly {kind} did not start: {error:?}"),
    };
    let pixels = small_pixels(64, 48, 9);
    let expires_at_ms = wall_clock_ms() + 60_000;
    let req = request("bad-result", 77, expires_at_ms, &pixels, 64, 48);
    let error = match worker.detect(&req, None) {
        Ok(outcome) => panic!("anomaly {kind} must not be accepted: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(
        error.code(),
        "invalid_worker_response",
        "anomaly {kind}: {error:?}"
    );
    assert!(
        matches!(error, DetectorError::InvalidWorkerResponse(_)),
        "anomaly {kind}: expected InvalidWorkerResponse, got {error:?}"
    );
    assert!(
        !error.message().is_empty(),
        "anomaly {kind}: message present"
    );
    let again = match worker.detect(&req, None) {
        Ok(outcome) => panic!("anomaly {kind}: poisoned worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(
        again.code(),
        "worker_exited",
        "anomaly {kind}: the bridge must kill and poison the bad worker"
    );
    match again {
        DetectorError::WorkerExited { code, stderr_tail } => {
            assert_eq!(code, None, "poisoned handle reports no live exit code");
            assert_eq!(stderr_tail, "worker is not running");
        }
        other => panic!("anomaly {kind}: expected WorkerExited, got {other:?}"),
    }
}

#[test]
fn bridge_validates_ready_and_exposes_configured_metadata() {
    let mut config = fake_config(&[]);
    config.vram_budget_mib = 640;
    config.min_confidence = 0.35;
    config.max_objects = 7;
    config.max_frame_bytes = 2 * 1024 * 1024;
    let worker = DetectorWorker::spawn(config, None).expect("fake detector worker must start");
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["engine"], "ssdlite320_mobilenet_v3_large_coco_v1");
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(
        ready["model_sha256"],
        "a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2"
    );
    assert_eq!(ready["weights_bytes"], 14_069_355u64);
    assert_eq!(ready["classes_count"], 80);
    assert_eq!(ready["min_confidence"], 0.35);
    assert_eq!(ready["max_objects"], 7);
    assert_eq!(ready["max_frame_bytes"], 2 * 1024 * 1024);
    assert_eq!(ready["vram"]["budget_mib"], 640);
    assert_eq!(ready["cpu_fallback"], false);
    assert_eq!(worker.config().vram_budget_mib, 640);
    assert_eq!(worker.config().min_confidence, 0.35);
    assert_eq!(worker.config().max_objects, 7);
    assert_eq!(worker.config().max_frame_bytes, 2 * 1024 * 1024);
    assert_eq!(worker.config().startup_ms, 15_000);
    assert_eq!(worker.config().request_ms, 20_000);
    drop(worker);
}

#[test]
fn bridge_rejects_tampered_or_mismatched_ready_lines_and_reaps_the_child() {
    for kind in [
        "protocol",
        "engine",
        "engine_version",
        "torch",
        "cuda",
        "device",
        "device_name",
        "budget",
        "network",
        "missing-vram",
        "wrong-sha",
        "weights-bytes",
        "classes-count",
        "max-objects",
        "min-confidence",
        "max-frame-bytes",
        "missing-field",
        "cpu-fallback",
        "bare-cuda",
    ] {
        let config = config_with_extra(&["--bad-ready", kind]);
        match DetectorWorker::spawn(config, None) {
            Ok(_) => panic!("bad ready line {kind} must be rejected"),
            Err(error) => {
                assert_eq!(
                    error.code(),
                    "invalid_worker_response",
                    "bad ready {kind}: {error:?}"
                );
                assert!(
                    matches!(error, DetectorError::InvalidWorkerResponse(_)),
                    "bad ready {kind}: expected InvalidWorkerResponse, got {error:?}"
                );
                assert!(
                    !error.message().is_empty(),
                    "bad ready {kind}: message present"
                );
            }
        }
    }
    // The fake always announces cuda:0; configuring another device index must
    // fail closed instead of accepting a worker on an unexpected GPU.
    let mut mismatched = fake_config(&[]);
    mismatched.device_index = 1;
    let error = match DetectorWorker::spawn(mismatched, None) {
        Ok(_) => panic!("device index mismatch must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "invalid_worker_response");
    assert!(
        error.message().contains("device_index"),
        "{}",
        error.message()
    );
}

#[test]
fn bridge_maps_typed_startup_refusals_to_errors_with_engine_code_details_and_exit_code() {
    for (code, exit_code, resource) in [
        ("cuda_unavailable", 2, true),
        ("vram_insufficient", 3, true),
        ("model_checksum_mismatch", 4, false),
        ("custom_startup_refusal", 7, false),
    ] {
        let config = config_with_extra(&[
            "--startup-refuse-code",
            code,
            "--startup-exit-code",
            &exit_code.to_string(),
        ]);
        let error = match DetectorWorker::spawn(config, None) {
            Ok(_) => panic!("startup refusal {code} must not produce a worker"),
            Err(error) => error,
        };
        match &error {
            DetectorError::StartupRefused {
                code: got_code,
                message,
                details,
                exit_code: got_exit,
            } => {
                assert_eq!(got_code, code);
                assert!(
                    message.contains("deterministic fake startup refusal"),
                    "{message:?}"
                );
                assert_eq!(details["budget_mib"], 512);
                assert_eq!(details["free_mib"], 128.0);
                assert_eq!(
                    *got_exit,
                    Some(exit_code),
                    "exit code is preserved for {code}"
                );
            }
            other => panic!("expected StartupRefused, got {other:?}"),
        }
        assert_eq!(error.code(), code, "engine code is preserved");
        assert_eq!(
            error.details().map(|value| &value["free_mib"]),
            Some(&serde_json::json!(128.0))
        );
        assert!(error.message().contains(code), "{}", error.message());
        assert_eq!(
            error.is_resource_refusal(),
            resource,
            "resource refusal classification for {code}"
        );
    }
}

#[test]
fn spawn_bounds_startup_by_timeout_and_cancel_and_reports_missing_ready_as_worker_exited() {
    let mut timed = config_with_extra(&["--ready-delay-ms", "1500"]);
    timed.startup_ms = 250;
    let started = Instant::now();
    let error = match DetectorWorker::spawn(timed, None) {
        Ok(_) => panic!("delayed ready must hit the startup timeout"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        DetectorError::Timeout { phase, timeout_ms } => {
            assert_eq!(*phase, "startup");
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected startup Timeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(200),
        "waited for the startup budget, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "startup wait must be bounded, took {elapsed:?}"
    );
    assert_eq!(error.code(), "worker_timeout");

    let mut cancellable = config_with_extra(&["--ready-delay-ms", "1500"]);
    cancellable.startup_ms = 10_000;
    let cancel_flag = Arc::new(AtomicUsize::new(0));
    let setter = cancel_flag.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        setter.store(1, Ordering::SeqCst);
    });
    let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
    let started = Instant::now();
    let error = match DetectorWorker::spawn(cancellable, Some(&probe)) {
        Ok(_) => panic!("delayed startup must be cancellable"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(error.code(), "cancelled");
    assert_eq!(error, DetectorError::Cancelled);
    assert!(
        elapsed >= Duration::from_millis(100),
        "cancel was requested after 150 ms, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "startup cancel must settle quickly, took {elapsed:?}"
    );

    let pre_cancelled = match DetectorWorker::spawn(fake_config(&[]), Some(&|| true)) {
        Ok(_) => panic!("a pre-set cancel must not spawn a ready worker"),
        Err(error) => error,
    };
    assert_eq!(pre_cancelled, DetectorError::Cancelled);

    // A child that exits without emitting any ready line: EOF is a typed
    // WorkerExited carrying its exit code, never an accepted worker.
    let script = unique_temp_path("hr-local-detector-silent-exit").with_extension("py");
    std::fs::write(&script, "import sys\nsys.exit(9)\n").unwrap();
    let config = DetectorConfig::new(&script, dummy_weights())
        .python_program(python_program())
        .with_timeouts_ms(5_000, 5_000);
    let started = Instant::now();
    let error = match DetectorWorker::spawn(config, None) {
        Ok(_) => panic!("a silent exit before ready must not be accepted"),
        Err(error) => error,
    };
    let _ = std::fs::remove_file(&script);
    match &error {
        DetectorError::WorkerExited { code, stderr_tail } => {
            assert_eq!(*code, Some(9), "missing ready exposes the child exit code");
            assert!(stderr_tail.len() < 1_000);
        }
        other => panic!("expected WorkerExited for missing ready, got {other:?}"),
    }
    assert_eq!(error.code(), "worker_exited");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "silent exit settles promptly"
    );
}

#[test]
fn bridge_serves_two_consecutive_requests_on_one_child_and_builds_sanitized_signal_payload() {
    let log = unique_temp_path("hr-local-detector-warm");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&["--lifecycle-log", log.to_str().unwrap()]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake warm worker must start");
    assert_one_ready_and_detects(&lifecycle_events(&log), &[]);

    let pixels_a = small_pixels(64, 48, 3);
    let expires_a = wall_clock_ms() + 60_000;
    let req_a = request("warm-1", 11, expires_a, &pixels_a, 64, 48);
    let outcome_a = worker
        .detect(&req_a, None)
        .unwrap_or_else(|error| panic!("warm detect 1 failed: {error:?}"));
    let payload_a = outcome_a
        .signal_payload()
        .expect("Detected yields a signal payload");
    let signal_keys: BTreeSet<&str> = payload_a
        .as_object()
        .expect("signal payload is an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        signal_keys,
        BTreeSet::from([
            "kind",
            "operator",
            "generation",
            "expires_at_ms",
            "width",
            "height",
            "objects"
        ])
    );
    assert_eq!(payload_a["kind"], "detector.result");
    assert_eq!(payload_a["operator"], "local_detector.ssdlite320");
    assert_eq!(payload_a["generation"], 11);
    assert_eq!(payload_a["expires_at_ms"], expires_a);
    assert_eq!(payload_a["width"], 64);
    assert_eq!(payload_a["height"], 48);
    match &outcome_a {
        DetectorOutcome::Detected {
            request_id,
            generation,
            expires_at_ms,
            width,
            height,
            objects,
            completed_at_ms,
            latency_ms,
            memory,
        } => {
            assert_eq!(request_id, "warm-1");
            assert_eq!(*generation, 11);
            assert_eq!(*expires_at_ms, expires_a);
            assert_eq!((*width, *height), (64, 48));
            assert_eq!(
                objects.len(),
                5,
                "default fake candidates above 0.30: {objects:?}"
            );
            let labels: Vec<&str> = objects.iter().map(|object| object.label.as_str()).collect();
            assert_eq!(labels, ["cell phone", "laptop", "person", "cup", "book"]);
            assert_eq!(objects[0].label_id, 77, "cell phone is torchvision slot 77");
            assert_eq!(objects[1].label_id, 73, "laptop is torchvision slot 73");
            assert_eq!(objects[2].label_id, 1, "person is torchvision slot 1");
            assert_eq!(objects[3].label_id, 47, "cup is torchvision slot 47");
            assert_eq!(objects[4].label_id, 84, "book is torchvision slot 84");
            assert_eq!(objects[0].confidence, 0.91);
            assert_eq!(objects[0].bbox, [16.0, 7.0, 35.0, 32.0]);
            let mut previous = f64::INFINITY;
            for object in objects {
                assert!(object.confidence.is_finite());
                assert!((0.0..=1.0).contains(&object.confidence));
                assert!(
                    object.confidence <= previous,
                    "confidence is non-increasing"
                );
                previous = object.confidence;
                assert!(object.bbox.iter().all(|value| value.is_finite()));
                assert!(
                    0.0 <= object.bbox[0]
                        && object.bbox[0] < object.bbox[2]
                        && object.bbox[2] <= 64.0
                );
                assert!(
                    0.0 <= object.bbox[1]
                        && object.bbox[1] < object.bbox[3]
                        && object.bbox[3] <= 48.0
                );
            }
            assert!(
                *completed_at_ms < expires_a,
                "ok result completed before expiry"
            );
            assert!(latency_ms.is_finite() && *latency_ms >= 0.0);
            assert_eq!(memory.budget_mib, 512);
            assert!(memory.peak_allocated_mib >= 0.0 && memory.reserved_mib >= 0.0);
        }
        other => panic!("expected Detected for warm-1, got {other:?}"),
    }
    let payload_objects = payload_a["objects"]
        .as_array()
        .expect("payload objects array");
    assert_eq!(payload_objects.len(), 5);
    for (payload_object, typed) in payload_objects
        .iter()
        .zip(outcome_a.objects().expect("Detected exposes objects"))
    {
        let keys: BTreeSet<&str> = payload_object
            .as_object()
            .expect("payload object is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from(["label", "confidence", "bbox"]),
            "signal objects carry exactly label, confidence and bbox (no label_id)"
        );
        assert_eq!(payload_object["label"], typed.label);
        assert_eq!(payload_object["confidence"], typed.confidence);
        assert_eq!(payload_object["bbox"], serde_json::json!(typed.bbox));
    }
    let serialized = payload_a.to_string();
    for forbidden in [
        "warm-1",
        "request_id",
        "label_id",
        "latency",
        "memory",
        "completed_at_ms",
        "base64",
        "pixels",
        "weights",
        "local-detector",
        "model-manifest",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "signal payload must not leak {forbidden:?}: {serialized}"
        );
    }
    let pid = assert_one_ready_and_detects(&lifecycle_events(&log), &["warm-1"]);

    let pixels_b = small_pixels(80, 40, 5);
    let expires_b = wall_clock_ms() + 60_000;
    let req_b = request("warm-2", 12, expires_b, &pixels_b, 80, 40);
    let outcome_b = worker
        .detect(&req_b, None)
        .unwrap_or_else(|error| panic!("warm detect 2 failed: {error:?}"));
    let payload_b = outcome_b
        .signal_payload()
        .expect("Detected yields a signal payload");
    assert_eq!(payload_b["generation"], 12);
    assert_eq!(payload_b["expires_at_ms"], expires_b);
    assert_eq!(payload_b["width"], 80);
    assert_eq!(payload_b["height"], 40);
    let serialized_b = payload_b.to_string();
    assert!(
        !serialized_b.contains("warm-2"),
        "request_id must not reach the signal payload"
    );
    assert!(
        !serialized_b.contains("warm-1"),
        "no stale previous payload fields"
    );
    match &outcome_b {
        DetectorOutcome::Detected {
            request_id,
            generation,
            expires_at_ms,
            width,
            height,
            objects,
            ..
        } => {
            assert_eq!(request_id, "warm-2");
            assert_eq!(*generation, 12);
            assert_eq!(*expires_at_ms, expires_b);
            assert_eq!((*width, *height), (80, 40));
            assert_eq!(objects.len(), 5);
            assert_eq!(objects[0].bbox, [20.0, 6.0, 44.0, 27.0]);
        }
        other => panic!("expected Detected for warm-2, got {other:?}"),
    }
    let events = lifecycle_events(&log);
    assert_eq!(
        assert_one_ready_and_detects(&events, &["warm-1", "warm-2"]),
        pid,
        "both successful responses came from the same process, which never re-announced ready"
    );
    let detects: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "detect")
        .collect();
    assert_eq!(detects[0]["generation"], 11);
    assert_eq!(detects[1]["generation"], 12);
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn bridge_honors_configured_thresholds_and_object_cap() {
    let mut config = fake_config(&[]);
    config.min_confidence = 0.5;
    config.max_objects = 2;
    let mut worker = DetectorWorker::spawn(config, None).expect("fake threshold worker must start");
    assert_eq!(worker.ready()["min_confidence"], 0.5);
    assert_eq!(worker.ready()["max_objects"], 2);
    let pixels = small_pixels(64, 48, 4);
    let expires = wall_clock_ms() + 60_000;
    let req = request("thresholds", 5, expires, &pixels, 64, 48);
    let outcome = worker
        .detect(&req, None)
        .expect("threshold detect must succeed");
    match &outcome {
        DetectorOutcome::Detected { objects, .. } => {
            let labels: Vec<&str> = objects.iter().map(|object| object.label.as_str()).collect();
            assert_eq!(
                labels,
                ["cell phone", "laptop"],
                "0.50 threshold keeps only two candidates"
            );
            assert_eq!(objects.len(), 2, "max_objects=2 truncates the rest");
            for object in objects {
                assert!(object.confidence >= 0.5);
            }
        }
        other => panic!("expected Detected, got {other:?}"),
    }
    drop(worker);
}

#[test]
fn non_increasing_confidence_allows_ties() {
    let config = config_with_extra(&["--anomaly", "confidence_tie"]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake tie worker must start");
    let pixels = small_pixels(64, 48, 6);
    let expires = wall_clock_ms() + 60_000;
    let req = request("tie-allowed", 6, expires, &pixels, 64, 48);
    let outcome = worker
        .detect(&req, None)
        .expect("non-increasing confidence with equal adjacent values must be accepted");
    match &outcome {
        DetectorOutcome::Detected { objects, .. } => {
            assert_eq!(objects.len(), 5);
            assert_eq!(objects[0].confidence, 0.74);
            assert_eq!(objects[1].confidence, 0.74);
            assert!(objects[0].confidence >= objects[1].confidence);
            assert_eq!(objects[2].confidence, 0.61);
        }
        other => panic!("expected Detected for tied confidence, got {other:?}"),
    }
    // Ties are a valid success, so the same child stays usable.
    let expires2 = wall_clock_ms() + 60_000;
    let req2 = request("tie-allowed-2", 7, expires2, &pixels, 64, 48);
    assert!(matches!(
        worker.detect(&req2, None),
        Ok(DetectorOutcome::Detected { .. })
    ));
    drop(worker);
}

#[test]
fn expired_requests_are_not_dispatched_and_the_worker_stays_usable() {
    let log = unique_temp_path("hr-local-detector-expired");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&["--lifecycle-log", log.to_str().unwrap()]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake expired worker must start");
    let pid = assert_one_ready_and_detects(&lifecycle_events(&log), &[]);

    let pixels = small_pixels(64, 48, 7);
    let boundary = wall_clock_ms();
    // Half-open: now >= expires is expired. Passing the captured wall-clock
    // instant as expires makes this deterministically at/past the boundary.
    let expired_req = request("expired-half-open", 3, boundary, &pixels, 64, 48);
    let outcome = worker
        .detect(&expired_req, None)
        .expect("pre-dispatch expiry is an Expired outcome, not an error");
    match &outcome {
        DetectorOutcome::Expired {
            request_id,
            generation,
            expires_at_ms,
            reason,
            observed_at_ms,
        } => {
            assert_eq!(request_id, "expired-half-open");
            assert_eq!(*generation, 3);
            assert_eq!(*expires_at_ms, boundary);
            assert_eq!(reason, "expired_before_dispatch");
            let observed = observed_at_ms.expect("bridge observes wall clock");
            assert!(observed >= *expires_at_ms, "half-open expiry observation");
        }
        other => panic!("expected Expired, got {other:?}"),
    }
    assert!(outcome.objects().is_none(), "Expired exposes no objects");
    assert!(
        outcome.signal_payload().is_none(),
        "Expired yields no signal payload"
    );
    assert_one_ready_and_detects(&lifecycle_events(&log), &[]);

    let fresh_expires = wall_clock_ms() + 60_000;
    let fresh = request("after-expired", 4, fresh_expires, &pixels, 64, 48);
    let fresh_outcome = worker
        .detect(&fresh, None)
        .expect("worker must remain usable after a pre-dispatch expiry");
    match &fresh_outcome {
        DetectorOutcome::Detected {
            request_id,
            generation,
            objects,
            ..
        } => {
            assert_eq!(request_id, "after-expired");
            assert_eq!(*generation, 4);
            assert_eq!(objects.len(), 5);
        }
        other => panic!("expected Detected after an expired request, got {other:?}"),
    }
    let events = lifecycle_events(&log);
    assert_eq!(
        assert_one_ready_and_detects(&events, &["after-expired"]),
        pid,
        "the expired request was never encoded/dispatched and the same child served the fresh one"
    );
    let detects: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "detect")
        .collect();
    assert_eq!(detects[0]["generation"], 4);
    assert_eq!(detects[0]["expires_at_ms"], fresh_expires);
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn worker_reported_expired_yields_expired_without_objects_and_keeps_the_child_alive() {
    let log = unique_temp_path("hr-local-detector-worker-expired");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&[
        "--expire-after-inference",
        "--lifecycle-log",
        log.to_str().unwrap(),
    ]);
    let mut worker =
        DetectorWorker::spawn(config, None).expect("fake expired-after worker must start");
    let pid = assert_one_ready_and_detects(&lifecycle_events(&log), &[]);
    let pixels = small_pixels(64, 48, 8);
    for (index, request_id) in ["worker-expired-1", "worker-expired-2"]
        .into_iter()
        .enumerate()
    {
        let expires = wall_clock_ms() + 60_000;
        let generation = 100 + index as u64;
        let req = request(request_id, generation, expires, &pixels, 64, 48);
        let outcome = worker
            .detect(&req, None)
            .expect("worker-reported expiry is an outcome, not an error");
        match &outcome {
            DetectorOutcome::Expired {
                request_id: got_id,
                generation: got_generation,
                expires_at_ms,
                reason,
                observed_at_ms,
            } => {
                assert_eq!(got_id, request_id);
                assert_eq!(*got_generation, generation);
                assert_eq!(*expires_at_ms, expires);
                assert_eq!(reason, "expired_after_inference");
                let observed = observed_at_ms.expect("worker reports observed_at_ms");
                assert!(
                    observed >= *expires_at_ms,
                    "observed_at_ms >= expires_at_ms"
                );
            }
            other => panic!("expected Expired for {request_id}, got {other:?}"),
        }
        assert!(outcome.objects().is_none(), "expired carries no objects");
        assert!(
            outcome.signal_payload().is_none(),
            "expired yields no signal payload"
        );
    }
    let events = lifecycle_events(&log);
    assert_eq!(
        assert_one_ready_and_detects(&events, &["worker-expired-1", "worker-expired-2"]),
        pid,
        "the same child served a second request after reporting expired"
    );
    let detects: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "detect")
        .collect();
    assert_eq!(detects[0]["generation"], 100);
    assert_eq!(detects[1]["generation"], 101);
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn valid_result_delivered_after_expiry_discards_objects_and_keeps_the_child_alive() {
    let log = unique_temp_path("hr-local-detector-stale-delivery");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&[
        "--hold-result-ms",
        "1500",
        "--lifecycle-log",
        log.to_str().unwrap(),
    ]);
    let mut worker =
        DetectorWorker::spawn(config, None).expect("fake hold-result worker must start");
    let pixels = small_pixels(64, 48, 10);
    let expires = wall_clock_ms() + 1200;
    let stale = request("stale-delivery", 42, expires, &pixels, 64, 48);
    let started = Instant::now();
    let outcome = worker
        .detect(&stale, None)
        .expect("a valid ok result delivered after expiry is Expired, not an error");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1_200),
        "the fake held the result for 1500 ms, returned after {elapsed:?}"
    );
    assert!(
        wall_clock_ms() >= expires,
        "delivery observation is at/after expiry"
    );
    match &outcome {
        DetectorOutcome::Expired {
            request_id,
            generation,
            expires_at_ms,
            reason,
            observed_at_ms,
        } => {
            assert_eq!(request_id, "stale-delivery");
            assert_eq!(*generation, 42);
            assert_eq!(*expires_at_ms, expires);
            assert_eq!(reason, "expired_on_delivery");
            assert!(observed_at_ms.expect("bridge observes delivery time") >= *expires_at_ms);
        }
        other => panic!("expected delivery-time Expired, got {other:?}"),
    }
    assert!(
        outcome.objects().is_none(),
        "stale objects must be discarded"
    );
    assert!(
        outcome.signal_payload().is_none(),
        "no signal payload for expired objects"
    );
    let events = lifecycle_events(&log);
    let pid = assert_one_ready_and_detects(&events, &["stale-delivery"]);

    let fresh_expires = wall_clock_ms() + 60_000;
    let fresh = request("fresh-after-stale", 43, fresh_expires, &pixels, 64, 48);
    let fresh_outcome = worker
        .detect(&fresh, None)
        .expect("delivery-time expiry must not poison the worker");
    match &fresh_outcome {
        DetectorOutcome::Detected {
            request_id,
            objects,
            ..
        } => {
            assert_eq!(request_id, "fresh-after-stale");
            assert_eq!(objects.len(), 5);
        }
        other => panic!("expected Detected for the fresh request, got {other:?}"),
    }
    assert_eq!(
        assert_one_ready_and_detects(
            &lifecycle_events(&log),
            &["stale-delivery", "fresh-after-stale"]
        ),
        pid,
        "same child process served both; delivery expiry did not kill or respawn it"
    );
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn bridge_rejects_malformed_envelopes_and_poisons_the_worker() {
    for kind in [
        "invalid_json",
        "unknown_status",
        "wrong_request_id",
        "wrong_generation",
        "wrong_expires",
        "wrong_dimensions",
        "missing_objects",
        "missing_width",
        "missing_echo",
        "wrong_type",
        "extra_top_level",
        "completed_after_expiry",
        "expired_with_objects",
    ] {
        assert_anomaly_poisons(kind);
    }
}

#[test]
fn bridge_rejects_invalid_objects_and_poisons_the_worker() {
    for kind in [
        "bad_confidence",
        "nan_confidence",
        "inf_confidence",
        "negative_confidence",
        "bbox_reversed",
        "bbox_out_of_bounds",
        "bbox_zero_area",
        "bbox_wrong_length",
        "unknown_label",
        "placeholder_label",
        "label_id_mismatch",
        "case_label",
        "object_extra_field",
        "too_many_objects",
        "confidence_increasing",
    ] {
        assert_anomaly_poisons(kind);
    }
}

#[test]
fn bridge_maps_worker_refusal_to_typed_refused_and_poisons_the_worker() {
    for (refuse_code, resource) in [
        ("cuda_oom", true),
        ("vram_budget_exceeded", true),
        ("invalid_engine_output", false),
        ("worker_internal", false),
    ] {
        let config = config_with_extra(&["--mode", "refuse", "--refuse-code", refuse_code]);
        let mut worker =
            DetectorWorker::spawn(config, None).expect("fake refuse worker must start");
        let pixels = small_pixels(64, 48, 18);
        let expires = wall_clock_ms() + 60_000;
        let req = request("refused-request", 8, expires, &pixels, 64, 48);
        let error = match worker.detect(&req, None) {
            Ok(outcome) => panic!("refused status must be an error, got {outcome:?}"),
            Err(error) => error,
        };
        match &error {
            DetectorError::Refused { code, message } => {
                assert_eq!(code, refuse_code, "engine refusal code is preserved");
                assert!(
                    message.contains("deterministic fake local detector refusal"),
                    "engine refusal message is preserved: {message:?}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(error.code(), refuse_code, "code() exposes the engine code");
        assert!(error.message().contains(refuse_code), "{}", error.message());
        assert!(
            error.details().is_none(),
            "in-band refusal has no startup details object"
        );
        assert_eq!(
            error.is_resource_refusal(),
            resource,
            "resource classification for {refuse_code}"
        );
        // Every Refused error kills and poisons this handle: no automatic retry.
        let again = worker
            .detect(&req, None)
            .expect_err("a refused worker must stay poisoned");
        assert_eq!(again.code(), "worker_exited");
    }
}

#[test]
fn pre_dispatch_cancel_poisons_without_dispatching_anything() {
    let log = unique_temp_path("hr-local-detector-cancel-predispatch");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&["--lifecycle-log", log.to_str().unwrap()]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake cancel worker must start");
    let pid = assert_one_ready_and_detects(&lifecycle_events(&log), &[]);
    let pixels = small_pixels(64, 48, 19);
    let req = request(
        "cancelled-before-dispatch",
        9,
        wall_clock_ms() + 60_000,
        &pixels,
        64,
        48,
    );
    let error = match worker.detect(&req, Some(&|| true)) {
        Ok(outcome) => panic!("pre-dispatch cancel must return an error, got {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(error, DetectorError::Cancelled);
    assert_eq!(error.code(), "cancelled");
    // Cancellation poisons the handle; no request reached the child and no
    // replacement child was spawned.
    let again = worker
        .detect(&req, None)
        .expect_err("cancelled worker must stay poisoned");
    assert_eq!(again.code(), "worker_exited");
    assert_eq!(
        assert_one_ready_and_detects(&lifecycle_events(&log), &[]),
        pid,
        "pre-dispatch cancel neither dispatched a request nor reloaded the worker"
    );
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn bridge_reports_worker_crash_as_typed_worker_exited_with_stderr_tail() {
    let config = config_with_extra(&["--anomaly", "crash"]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake crash worker must start");
    let pixels = small_pixels(64, 48, 11);
    let expires = wall_clock_ms() + 60_000;
    let req = request("crash-check", 5, expires, &pixels, 64, 48);
    let error = match worker.detect(&req, None) {
        Ok(outcome) => panic!("crashing worker must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    match &error {
        DetectorError::WorkerExited { code, stderr_tail } => {
            assert_eq!(
                *code,
                Some(7),
                "exit status from the mid-request crash: {error:?}"
            );
            assert!(
                stderr_tail.contains("fake-stderr-marker"),
                "stderr diagnostic was captured: {stderr_tail:?}"
            );
            assert!(
                stderr_tail.len() < 1_000,
                "stderr tail is bounded: {stderr_tail:?}"
            );
        }
        other => panic!("expected WorkerExited, got {other:?}"),
    }
    assert_eq!(error.code(), "worker_exited");
    let again = match worker.detect(&req, None) {
        Ok(outcome) => panic!("exited worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
    drop(worker);
}

#[test]
fn bridge_drains_noisy_stderr_but_retains_only_a_bounded_tail() {
    let config = config_with_extra(&["--stderr-bytes", "200000", "--anomaly", "crash"]);
    let mut worker = DetectorWorker::spawn(config, None)
        .expect("a child flooding stderr before ready must still reach ready");
    let pixels = small_pixels(64, 48, 12);
    let expires = wall_clock_ms() + 60_000;
    let req = request("stderr-bound", 6, expires, &pixels, 64, 48);
    let error = match worker.detect(&req, None) {
        Ok(outcome) => panic!("crash worker must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    match &error {
        DetectorError::WorkerExited { code, stderr_tail } => {
            assert_eq!(*code, Some(7));
            assert!(
                stderr_tail.contains("stderr-flood-marker"),
                "flood line is kept truncated: {stderr_tail:?}"
            );
            assert!(
                stderr_tail.contains("stderr-flood-tail"),
                "tail marker survived the flood"
            );
            assert!(
                stderr_tail.contains("fake-stderr-marker"),
                "final diagnostic kept"
            );
            assert!(
                stderr_tail.len() <= 5_000,
                "stderr tail stays bounded (got {} bytes): {stderr_tail:?}",
                stderr_tail.len()
            );
            assert!(
                stderr_tail.matches('y').count() <= 240,
                "one huge stderr line is truncated to 240 characters, got {} y bytes",
                stderr_tail.matches('y').count()
            );
            assert!(!stderr_tail.contains(&"y".repeat(241)));
        }
        other => panic!("expected WorkerExited, got {other:?}"),
    }
    drop(worker);
}

#[test]
fn bridge_bounds_stalled_writes_and_hanging_responses_by_timeout_and_cancel_and_poisons() {
    let big = vec![7u8; 1024 * 1024 * 4];

    // 1) A 1024x1024 frame becomes a ~5.6 MB request line; --mode no-read emits
    // ready then never reads stdin, so the writer thread blocks on a full pipe.
    let mut timed_write = config_with_extra(&["--mode", "no-read"]);
    timed_write.request_ms = 250;
    let mut worker = DetectorWorker::spawn(timed_write, None).expect("no-read worker must start");
    let expires = wall_clock_ms() + 60_000;
    let stall_timeout = request("stall-timeout", 1, expires, &big, 1024, 1024);
    let started = Instant::now();
    let error = match worker.detect(&stall_timeout, None) {
        Ok(outcome) => panic!("stalled stdin must time out, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        DetectorError::Timeout { phase, timeout_ms } => {
            assert_eq!(
                *phase, "request_write",
                "timeout attributed to the blocked write"
            );
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected request_write Timeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(200),
        "used the request budget, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "blocked write is bounded, took {elapsed:?}"
    );
    assert_eq!(
        worker.detect(&stall_timeout, None).unwrap_err().code(),
        "worker_exited"
    );
    drop(worker);

    // 2) The same stalled write cancelled after 150 ms, well before its 10 s deadline.
    let mut cancel_write = config_with_extra(&["--mode", "no-read"]);
    cancel_write.request_ms = 10_000;
    let mut worker = DetectorWorker::spawn(cancel_write, None).expect("no-read worker must start");
    let cancel_flag = Arc::new(AtomicUsize::new(0));
    let setter = cancel_flag.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        setter.store(1, Ordering::SeqCst);
    });
    let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
    let stall_cancel = request(
        "stall-cancel",
        2,
        wall_clock_ms() + 60_000,
        &big,
        1024,
        1024,
    );
    let started = Instant::now();
    let error = match worker.detect(&stall_cancel, Some(&probe)) {
        Ok(outcome) => panic!("stalled stdin must be cancellable, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(
        error.code(),
        "cancelled",
        "cancel interrupts the blocked write: {error:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(100),
        "cancel was requested at 150 ms, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "write cancel settles quickly, took {elapsed:?}"
    );
    assert_eq!(
        worker.detect(&stall_cancel, None).unwrap_err().code(),
        "worker_exited"
    );
    drop(worker);

    // 3) --mode hang reads and validates the request, then sleeps 30 s without
    // answering: the response wait must hit its shared deadline.
    let pixels = small_pixels(64, 48, 13);
    let mut timed_read = config_with_extra(&["--mode", "hang"]);
    timed_read.request_ms = 250;
    let mut worker = DetectorWorker::spawn(timed_read, None).expect("hang worker must start");
    let hang_timeout = request("hang-timeout", 3, wall_clock_ms() + 60_000, &pixels, 64, 48);
    let started = Instant::now();
    let error = match worker.detect(&hang_timeout, None) {
        Ok(outcome) => panic!("hanging worker must time out, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    match &error {
        DetectorError::Timeout { phase, timeout_ms } => {
            assert_eq!(
                *phase, "detect",
                "timeout attributed to waiting for the result"
            );
            assert_eq!(*timeout_ms, 250);
        }
        other => panic!("expected detect Timeout, got {other:?}"),
    }
    assert!(
        elapsed >= Duration::from_millis(200),
        "used the timeout budget, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "hang timeout must settle quickly, took {elapsed:?}"
    );
    assert_eq!(
        worker.detect(&hang_timeout, None).unwrap_err().code(),
        "worker_exited"
    );
    drop(worker);

    // 4) The same hanging response cancelled after 150 ms under a 10 s deadline.
    let mut cancel_read = config_with_extra(&["--mode", "hang"]);
    cancel_read.request_ms = 10_000;
    let mut worker = DetectorWorker::spawn(cancel_read, None).expect("hang worker must start");
    let cancel_flag = Arc::new(AtomicUsize::new(0));
    let setter = cancel_flag.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        setter.store(1, Ordering::SeqCst);
    });
    let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
    let hang_cancel = request("hang-cancel", 4, wall_clock_ms() + 60_000, &pixels, 64, 48);
    let started = Instant::now();
    let error = match worker.detect(&hang_cancel, Some(&probe)) {
        Ok(outcome) => panic!("hanging worker must be cancellable, got {outcome:?}"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(
        error.code(),
        "cancelled",
        "cancel interrupts the response wait: {error:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(100),
        "cancel was requested at 150 ms, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "response cancel settles quickly, took {elapsed:?}"
    );
    assert_eq!(
        worker.detect(&hang_cancel, None).unwrap_err().code(),
        "worker_exited"
    );
    drop(worker);
}

#[test]
fn bridge_rejects_an_unterminated_oversized_response_while_reading_and_poisons() {
    let mut config = config_with_extra(&["--oversize-bytes", "5000"]);
    config.max_response_bytes = 1024;
    let mut worker = DetectorWorker::spawn(config, None).expect("fake oversize worker must start");
    let pixels = small_pixels(64, 48, 14);
    let expires = wall_clock_ms() + 60_000;
    let req = request("oversize-line", 5, expires, &pixels, 64, 48);
    let started = Instant::now();
    let error = match worker.detect(&req, None) {
        Ok(outcome) => panic!("oversized response must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "invalid_worker_response");
    assert!(
        error.message().contains("exceeds max_response_bytes 1024"),
        "bounded reader reports the configured cap: {}",
        error.message()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a no-newline response over the cap fails during reading, not at the request timeout, took {:?}",
        started.elapsed()
    );
    let again = match worker.detect(&req, None) {
        Ok(outcome) => panic!("oversize-poisoned worker accepted a request: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(again.code(), "worker_exited");
    drop(worker);
}

#[test]
fn invalid_requests_are_rejected_before_dispatch_and_keep_the_worker_usable() {
    let main_log = unique_temp_path("hr-local-detector-invalid-request-main");
    let small_log = unique_temp_path("hr-local-detector-invalid-request-small");
    let _ = std::fs::remove_file(&main_log);
    let _ = std::fs::remove_file(&small_log);
    let config = config_with_extra(&["--lifecycle-log", main_log.to_str().unwrap()]);
    let mut worker =
        DetectorWorker::spawn(config, None).expect("fake request-validation worker must start");
    let pixels = small_pixels(64, 48, 15);
    let expires = wall_clock_ms() + 60_000;
    let long_id = "a".repeat(65);
    let too_long_pixels = {
        let mut bytes = pixels.clone();
        bytes.push(0);
        bytes
    };

    assert_invalid_request(
        &mut worker,
        &request("", 1, expires, &pixels, 64, 48),
        "empty id",
    );
    assert_invalid_request(
        &mut worker,
        &request("bad id", 1, expires, &pixels, 64, 48),
        "id with space",
    );
    assert_invalid_request(
        &mut worker,
        &request("bad/id", 1, expires, &pixels, 64, 48),
        "id with slash",
    );
    assert_invalid_request(
        &mut worker,
        &request("bad?id", 1, expires, &pixels, 64, 48),
        "id with question mark",
    );
    assert_invalid_request(
        &mut worker,
        &request("é", 1, expires, &pixels, 64, 48),
        "non-ASCII id",
    );
    assert_invalid_request(
        &mut worker,
        &request(&long_id, 1, expires, &pixels, 64, 48),
        "65-character id",
    );
    assert_invalid_request(
        &mut worker,
        &request("bad-generation", u64::MAX, expires, &pixels, 64, 48),
        "generation above 2^63-1",
    );
    assert_invalid_request(
        &mut worker,
        &request("zero-expiry", 1, 0, &pixels, 64, 48),
        "zero expiry",
    );
    assert_invalid_request(
        &mut worker,
        &request("huge-expiry", 1, u64::MAX, &pixels, 64, 48),
        "expiry above 2^63-1",
    );
    assert_invalid_request(
        &mut worker,
        &request("zero-width", 1, expires, &pixels, 0, 48),
        "zero width",
    );
    assert_invalid_request(
        &mut worker,
        &request("zero-height", 1, expires, &pixels, 64, 0),
        "zero height",
    );
    assert_invalid_request(
        &mut worker,
        &request("wide-frame", 1, expires, &pixels, 4097, 1),
        "width above 4096",
    );
    assert_invalid_request(
        &mut worker,
        &request("tall-frame", 1, expires, &pixels, 1, 4097),
        "height above 4096",
    );
    assert_invalid_request(
        &mut worker,
        &request(
            "short-rgba",
            1,
            expires,
            &pixels[..pixels.len() - 1],
            64,
            48,
        ),
        "rgba one byte short",
    );
    assert_invalid_request(
        &mut worker,
        &request("long-rgba", 1, expires, &too_long_pixels, 64, 48),
        "rgba one byte long",
    );
    // RGBA length check precedes the frame-budget check for these malformed
    // frames, but the same bytes at the right dimensions must hit max_frame_bytes.
    let mut small_worker = {
        let mut cfg = fake_config(&["--lifecycle-log", small_log.to_str().unwrap()]);
        cfg.max_frame_bytes = 1024;
        DetectorWorker::spawn(cfg, None).expect("small-budget worker must start")
    };
    let over_budget = request("over-budget", 1, wall_clock_ms() + 60_000, &pixels, 64, 48);
    match small_worker.detect(&over_budget, None) {
        Err(DetectorError::InvalidRequest(message)) => {
            assert!(message.contains("max_frame_bytes 1024"), "{message}");
        }
        other => panic!("expected max_frame_bytes InvalidRequest, got {other:?}"),
    }
    // 16x16x4 = 1024 bytes is exactly the configured cap and remains valid.
    let at_cap_pixels = small_pixels(16, 16, 16);
    let at_cap = request(
        "at-cap",
        2,
        wall_clock_ms() + 60_000,
        &at_cap_pixels,
        16,
        16,
    );
    assert!(
        matches!(
            small_worker.detect(&at_cap, None),
            Ok(DetectorOutcome::Detected { .. })
        ),
        "a frame exactly at max_frame_bytes must be accepted"
    );
    drop(small_worker);

    // None of the locally rejected requests reached the main worker: only its
    // single ready event exists so far. It is still alive after all of them.
    assert_one_ready_and_detects(&lifecycle_events(&main_log), &[]);
    assert_one_ready_and_detects(&lifecycle_events(&small_log), &["at-cap"]);
    let fresh = request(
        "valid-after-invalid",
        3,
        wall_clock_ms() + 60_000,
        &pixels,
        64,
        48,
    );
    let outcome = worker
        .detect(&fresh, None)
        .expect("invalid local requests must not poison the worker");
    match &outcome {
        DetectorOutcome::Detected {
            request_id,
            objects,
            ..
        } => {
            assert_eq!(request_id, "valid-after-invalid");
            assert_eq!(objects.len(), 5);
        }
        other => panic!("expected Detected, got {other:?}"),
    }
    let events = lifecycle_events(&main_log);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "detect")
            .count(),
        1,
        "exactly the one valid request reached the main worker: {events:?}"
    );
    let pid = assert_one_ready_and_detects(&events, &["valid-after-invalid"]);
    let detects: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "detect")
        .collect();
    assert_eq!(
        detects[0]["generation"], 3,
        "the fresh request, not a rejected one, was served"
    );
    assert_eq!(detects[0]["pid"].as_u64(), Some(pid));
    drop(worker);
    let _ = std::fs::remove_file(&main_log);
    let _ = std::fs::remove_file(&small_log);
}

#[test]
fn invalid_bridge_configuration_is_rejected_before_any_child_spawns() {
    let mut cases: Vec<(&str, DetectorConfig)> = Vec::new();
    let mut cfg = fake_config(&[]);
    cfg.vram_budget_mib = 0;
    cases.push(("vram_budget_mib=0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.min_confidence = f64::NAN;
    cases.push(("min_confidence=NaN", cfg));
    let mut cfg = fake_config(&[]);
    cfg.min_confidence = f64::INFINITY;
    cases.push(("min_confidence=inf", cfg));
    let mut cfg = fake_config(&[]);
    cfg.min_confidence = -0.01;
    cases.push(("min_confidence<0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.min_confidence = 1.01;
    cases.push(("min_confidence>1", cfg));
    let mut cfg = fake_config(&[]);
    cfg.max_objects = 0;
    cases.push(("max_objects=0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.max_objects = 257;
    cases.push(("max_objects=257", cfg));
    let mut cfg = fake_config(&[]);
    cfg.max_frame_bytes = 0;
    cases.push(("max_frame_bytes=0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.max_frame_bytes = MAX_FRAME_BYTES_LIMIT + 1;
    cases.push(("max_frame_bytes above limit", cfg));
    let mut cfg = fake_config(&[]);
    cfg.max_response_bytes = 0;
    cases.push(("max_response_bytes=0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.startup_ms = 0;
    cases.push(("startup_ms=0", cfg));
    let mut cfg = fake_config(&[]);
    cfg.request_ms = 0;
    cases.push(("request_ms=0", cfg));
    let cfg = DetectorConfig::new(fake_worker(), "");
    cases.push(("empty weights path", cfg));

    for (name, config) in cases {
        match DetectorWorker::spawn(config, None) {
            Ok(_) => panic!("invalid configuration {name} must be rejected before spawning"),
            Err(error) => {
                assert_eq!(error.code(), "invalid_request", "{name}: {error:?}");
                assert!(
                    matches!(error, DetectorError::InvalidRequest(_)),
                    "{name}: expected InvalidRequest, got {error:?}"
                );
                assert!(!error.message().is_empty(), "{name}: message present");
            }
        }
    }
}

#[test]
fn spawn_rejects_ready_that_arrives_after_the_startup_deadline() {
    // A correct bridge must never accept a ready line that arrives after its
    // startup budget, even if recv_timeout wakes late and hands over the queued
    // line. The fake waits on the shared wall clock until 5 ms past the budget
    // (startup_ms starts before process creation in spawn()). The config is
    // built first and the target is computed as late as possible with a 5 ms
    // margin so scheduler preemption between taking the timestamp and entering
    // spawn() cannot move the deadline past the target.
    for _ in 0..3 {
        let startup_ms = 400u64;
        let mut config = config_with_extra(&["--ready-at-unix-ms", "0"]);
        config.startup_ms = startup_ms;
        let target = wall_clock_ms() + startup_ms + 5;
        config.extra_args[1] = target.to_string();
        let started = Instant::now();
        let error = match DetectorWorker::spawn(config, None) {
            Ok(_) => panic!("a ready line emitted after the startup deadline must be rejected"),
            Err(error) => error,
        };
        let elapsed = started.elapsed();
        match &error {
            DetectorError::Timeout { phase, timeout_ms } => {
                assert_eq!(*phase, "startup");
                assert_eq!(*timeout_ms, startup_ms);
            }
            other => panic!("expected startup Timeout for late ready, got {other:?}"),
        }
        assert!(
            elapsed >= Duration::from_millis(300),
            "the startup budget was consumed before timing out, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "late-ready startup timeout must settle soon after the deadline, took {elapsed:?}"
        );
        assert_eq!(error.code(), "worker_timeout");
    }
}

#[test]
fn detect_rejects_a_valid_result_that_arrives_after_the_request_deadline() {
    // --result-busy-ms makes the fake emit a structurally valid ok result at
    // least 82 ms after it read the request. The request budget is 80 ms, so
    // the line is always late by a small deterministic margin; the bridge must
    // report Timeout{phase:"detect"} and poison the handle, never Detected.
    for _ in 0..6 {
        let mut config = config_with_extra(&["--result-busy-ms", "82"]);
        config.request_ms = 80;
        let mut worker =
            DetectorWorker::spawn(config, None).expect("fake busy-result worker must start");
        let pixels = small_pixels(16, 16, 20);
        let req = request("late-result", 3, wall_clock_ms() + 60_000, &pixels, 16, 16);
        let started = Instant::now();
        let error = match worker.detect(&req, None) {
            Ok(outcome) => panic!(
                "a valid ok result emitted after the 80 ms deadline must not be accepted, got {outcome:?}"
            ),
            Err(error) => error,
        };
        let elapsed = started.elapsed();
        match &error {
            DetectorError::Timeout { phase, timeout_ms } => {
                assert_eq!(
                    *phase, "detect",
                    "a late result line must be a response-wait timeout: {error:?}"
                );
                assert_eq!(*timeout_ms, 80);
            }
            other => panic!("expected detect Timeout for a late result, got {other:?}"),
        }
        assert!(
            elapsed >= Duration::from_millis(60),
            "the request budget was consumed before timing out, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "late-result timeout must settle soon after the deadline, took {elapsed:?}"
        );
        let again = worker
            .detect(&req, None)
            .expect_err("a late-result timeout must poison the worker");
        assert_eq!(again.code(), "worker_exited");
    }
}

#[test]
fn cancel_that_flips_during_encoding_aborts_before_dispatch_and_poisons() {
    let log = unique_temp_path("hr-local-detector-cancel-encoding");
    let _ = std::fs::remove_file(&log);
    let config = config_with_extra(&["--lifecycle-log", log.to_str().unwrap()]);
    let mut worker =
        DetectorWorker::spawn(config, None).expect("fake encoding-cancel worker must start");
    let pid = assert_one_ready_and_detects(&lifecycle_events(&log), &[]);
    let pixels = small_pixels(256, 256, 24);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    // First call is the pre-dispatch cancel check (false, so encoding starts);
    // the first poll inside base64 encoding sees true and aborts before the
    // writer thread can ever receive a request line.
    let probe = move || counter.fetch_add(1, Ordering::SeqCst) >= 1;
    let req = request(
        "cancel-during-encoding",
        1,
        wall_clock_ms() + 60_000,
        &pixels,
        256,
        256,
    );
    let error = match worker.detect(&req, Some(&probe)) {
        Ok(outcome) => panic!("cancel during encoding must abort, got {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(error, DetectorError::Cancelled);
    assert_eq!(error.code(), "cancelled");
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "cancel was observed by a poll inside the base64 encoder"
    );
    let again = worker
        .detect(&req, None)
        .expect_err("encoding cancel must poison the worker");
    assert_eq!(again.code(), "worker_exited");
    assert_eq!(
        assert_one_ready_and_detects(&lifecycle_events(&log), &[]),
        pid,
        "the cancelled-in-encoding request was never dispatched"
    );
    drop(worker);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn bridge_bounds_top_level_error_code_and_message_and_poisons() {
    let config = config_with_extra(&["--anomaly", "top_level_error_big_code"]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake big-error worker must start");
    let pixels = small_pixels(64, 48, 23);
    let req = request(
        "big-error-code",
        5,
        wall_clock_ms() + 60_000,
        &pixels,
        64,
        48,
    );
    let error = match worker.detect(&req, None) {
        Ok(outcome) => panic!("a top-level error must not yield an outcome: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "invalid_worker_response");
    assert!(matches!(error, DetectorError::InvalidWorkerResponse(_)));
    let message = error.message();
    assert!(
        message.len() < 1024,
        "the 200000-byte top-level error code must not be copied into Error::message(), got {} bytes",
        message.len()
    );
    assert!(
        message.contains("invalid_worker_error"),
        "an invalid/oversized code is replaced by a fixed safe placeholder: {message:?}"
    );
    assert!(
        !message.contains("AAAA"),
        "oversized code bytes are not copied"
    );
    let again = worker
        .detect(&req, None)
        .expect_err("the error-poisoned worker must stay dead");
    assert_eq!(again.code(), "worker_exited");
}

#[test]
fn bounded_stdout_queue_stays_memory_bounded_during_a_valid_line_flood_and_poisons() {
    let log = unique_temp_path("hr-local-detector-flood-idle");
    let _ = std::fs::remove_file(&log);
    // 250000 valid JSON lines of ~1.1 KiB each (~275 MB total), every line far
    // below the default 1 MiB max_response_bytes. With an unbounded channel the
    // bridge working set grew to hundreds of MiB; with the bounded sync_channel
    // the reader blocks after one queued line + one pending line and the child
    // is back-pressured by its stdout pipe.
    let config = config_with_extra(&[
        "--flood-lines",
        "250000",
        "--flood-line-pad-bytes",
        "900",
        "--lifecycle-log",
        log.to_str().unwrap(),
    ]);
    let mut worker = DetectorWorker::spawn(config, None).expect("fake flood worker must start");
    let after_spawn_working_set = working_set_bytes();
    let pixels = small_pixels(32, 32, 21);
    let first = request(
        "flood-source",
        21,
        wall_clock_ms() + 60_000,
        &pixels,
        32,
        32,
    );
    let first_outcome = worker
        .detect(&first, None)
        .expect("the normal response before the flood must still succeed");
    assert!(matches!(first_outcome, DetectorOutcome::Detected { .. }));
    let flood_event = wait_for_lifecycle_event(&log, "flood", Duration::from_secs(5));
    assert_eq!(flood_event["lines"], 250000);
    assert_eq!(flood_event["pad_bytes"], 900);
    // Give an unbounded reader ample time to drain as much of the flood as it
    // can; the bounded one is parked in SyncSender::send after ~2 lines.
    std::thread::sleep(Duration::from_millis(800));
    if let (Some(before), Some(during)) = (after_spawn_working_set, working_set_bytes()) {
        let delta = during.saturating_sub(before);
        eprintln!(
            "flood working set evidence: after_spawn={before} bytes during={during} bytes delta={delta} bytes"
        );
        assert!(
            delta < 96 * 1024 * 1024,
            "a 250000-line valid-size flood must keep bridge memory bounded; working set grew {delta} bytes (before={before}, during={during})"
        );
    }
    // One stale flood line (valid expired JSON echoing the first request) is
    // queued; it must never satisfy a new request. The mismatch poisons/kills.
    let second = request("after-flood", 22, wall_clock_ms() + 60_000, &pixels, 32, 32);
    let error = match worker.detect(&second, None) {
        Ok(outcome) => panic!("queued flood lines must not be accepted as a response: {outcome:?}"),
        Err(error) => error,
    };
    assert_eq!(
        error.code(),
        "invalid_worker_response",
        "stale flood line: {error:?}"
    );
    let again = worker
        .detect(&second, None)
        .expect_err("a flood-desynchronised worker must stay poisoned");
    assert_eq!(again.code(), "worker_exited");
    let drop_started = Instant::now();
    drop(worker);
    assert!(
        drop_started.elapsed() < Duration::from_secs(3),
        "Drop must not deadlock on a reader parked in a bounded send, took {:?}",
        drop_started.elapsed()
    );
    let _ = std::fs::remove_file(&log);
}

#[test]
fn timeout_and_cancel_reclaim_a_worker_whose_stdout_is_flooding() {
    let big = vec![7u8; 1024 * 1024 * 4];
    for cancel_instead_of_timeout in [false, true] {
        let log = unique_temp_path("hr-local-detector-flood-reclaim");
        let _ = std::fs::remove_file(&log);
        let mut config = config_with_extra(&[
            "--flood-lines",
            "250000",
            "--flood-line-pad-bytes",
            "900",
            "--lifecycle-log",
            log.to_str().unwrap(),
        ]);
        config.request_ms = if cancel_instead_of_timeout {
            10_000
        } else {
            250
        };
        let mut worker = DetectorWorker::spawn(config, None).expect("fake flood worker must start");
        let pixels = small_pixels(16, 16, 22);
        let first = request("flood-source", 1, wall_clock_ms() + 60_000, &pixels, 16, 16);
        assert!(matches!(
            worker.detect(&first, None),
            Ok(DetectorOutcome::Detected { .. })
        ));
        wait_for_lifecycle_event(&log, "flood", Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(150));
        // The child is blocked writing its flooded stdout and the reader is
        // parked in the bounded send, so a large second request line cannot be
        // written/answered. Timeout or cancel must still settle and reclaim it.
        let second_id = if cancel_instead_of_timeout {
            "flood-cancel"
        } else {
            "flood-timeout"
        };
        let second = request(second_id, 2, wall_clock_ms() + 60_000, &big, 1024, 1024);
        let started = Instant::now();
        if cancel_instead_of_timeout {
            let cancel_flag = Arc::new(AtomicUsize::new(0));
            let setter = cancel_flag.clone();
            let canceller = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                setter.store(1, Ordering::SeqCst);
            });
            let probe = || cancel_flag.load(Ordering::SeqCst) != 0;
            let error = match worker.detect(&second, Some(&probe)) {
                Ok(outcome) => panic!("flooding stalled worker must be cancellable: {outcome:?}"),
                Err(error) => error,
            };
            let elapsed = started.elapsed();
            canceller.join().unwrap();
            assert_eq!(
                error.code(),
                "cancelled",
                "cancel during stdout flood: {error:?}"
            );
            assert!(
                elapsed >= Duration::from_millis(100),
                "cancel was requested at 150 ms, took {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "cancel while stdout flood blocks the worker must settle quickly, took {elapsed:?}"
            );
        } else {
            let error = match worker.detect(&second, None) {
                Ok(outcome) => panic!("flooding stalled worker must time out: {outcome:?}"),
                Err(error) => error,
            };
            let elapsed = started.elapsed();
            match &error {
                DetectorError::Timeout { phase, timeout_ms } => {
                    assert_eq!(
                        *phase, "request_write",
                        "the child blocked on stdout flood cannot consume the large request: {error:?}"
                    );
                    assert_eq!(*timeout_ms, 250);
                }
                other => panic!("expected request_write Timeout during flood, got {other:?}"),
            }
            assert!(
                elapsed >= Duration::from_millis(200),
                "the request budget was consumed, took {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "timeout while stdout flood blocks the worker must settle quickly, took {elapsed:?}"
            );
        }
        let again = worker
            .detect(&second, None)
            .expect_err("a flood-aborted worker must be poisoned");
        assert_eq!(again.code(), "worker_exited");
        let drop_started = Instant::now();
        drop(worker);
        assert!(
            drop_started.elapsed() < Duration::from_secs(3),
            "Drop after a flood abort must not deadlock on the reader/writer threads, took {:?}",
            drop_started.elapsed()
        );
        let _ = std::fs::remove_file(&log);
    }
}

#[test]
fn drop_sends_shutdown_and_bounds_the_wait_for_an_unresponsive_worker() {
    let marker = unique_temp_path("hr-local-detector-shutdown-marker");
    let _ = std::fs::remove_file(&marker);
    let config = config_with_extra(&["--shutdown-marker", marker.to_str().unwrap()]);
    let mut worker =
        DetectorWorker::spawn(config, None).expect("fake shutdown-marker worker must start");
    let pixels = small_pixels(16, 16, 17);
    let req = request("pre-shutdown", 9, wall_clock_ms() + 60_000, &pixels, 16, 16);
    assert!(matches!(
        worker.detect(&req, None),
        Ok(DetectorOutcome::Detected { .. })
    ));
    drop(worker);
    let raw =
        std::fs::read(&marker).expect("fake worker received the shutdown message sent by Drop");
    let value: Value = serde_json::from_slice(&raw).expect("shutdown marker is JSON");
    assert_eq!(value["event"], "shutdown");
    assert!(value["pid"].as_u64().is_some());
    let _ = std::fs::remove_file(&marker);

    // --mode no-read never reads stdin: shutdown cannot be consumed, so Drop
    // must wait only its bounded grace period and then kill/reap the child.
    let config = config_with_extra(&["--mode", "no-read"]);
    let worker = DetectorWorker::spawn(config, None).expect("no-read worker must start");
    let started = Instant::now();
    drop(worker);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "Drop must be bounded for a worker that never reads shutdown, took {elapsed:?}"
    );
}
