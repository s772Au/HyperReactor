//! Optional ignored real-GPU probe for the independent local detector bridge.
//!
//! One DetectorWorker::spawn followed by exactly two sequential detect calls on
//! that same worker, using the procedural synthetic icon fixture rendered in
//! memory by tools/local_detector/make_fixture.py. No user screen is captured,
//! no rendered image or weights are written into the repository, and the
//! temporary fixture directory is deleted immediately after reading its RGBA8
//! bytes. Results are a pipeline smoke on a cartoon scene, not UI accuracy.
//!
//! Run only with an external pinned checkpoint:
//!   HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1
//!   HR_LOCAL_DETECTOR_WEIGHTS=<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth
//!   cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features \
//!     --test local_detector_gpu -- --ignored --test-threads=1 --nocapture
//!
//! Optional sanitized evidence output: set HR_LOCAL_DETECTOR_BRIDGE_EVIDENCE_OUT
//! to an external scratch JSON path. It contains no pixels, base64, paths or
//! request ids.

use hyperreactor_kernel::local_detector::{
    DETECTOR_ENGINE, DetectorConfig, DetectorFrame, DetectorOutcome, DetectorRequest,
    DetectorWorker, MODEL_SHA256, wall_clock_ms,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const RUNS: u64 = 2;

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}

fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_DETECTOR_PYTHON").unwrap_or_else(|| "python".into())
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn elapsed_ms(duration: Duration) -> f64 {
    round3(duration.as_secs_f64() * 1000.0)
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()))
}

/// Render the repository's procedural icon fixture with Pillow into an
/// external temp directory, read the RGBA8 bytes into memory, then delete it.
fn write_synthetic_fixture() -> Vec<u8> {
    let out_dir = unique_temp_dir("hr-local-detector-bridge-fixture");
    let status = Command::new(python_program())
        .arg(repo_path("tools/local_detector/make_fixture.py"))
        .arg("--out")
        .arg(&out_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("python make_fixture.py starts");
    assert!(
        status.success(),
        "make_fixture.py must succeed (Pillow is required)"
    );
    let rgba = std::fs::read(out_dir.join("synthetic_detector_scene.rgba8"))
        .expect("synthetic RGBA8 fixture exists");
    let _ = std::fs::remove_dir_all(&out_dir);
    rgba
}

fn probe_python_environment() -> Value {
    let script = concat!(
        "import json, platform, sys, time; ",
        "print(json.dumps({'os': platform.platform(), 'python': sys.version.split()[0], ",
        "'generated_at_utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}, separators=(',', ':')))"
    );
    let output = Command::new(python_program())
        .args(["-c", script])
        .output()
        .expect("python environment probe starts");
    assert!(output.status.success(), "python environment probe failed");
    serde_json::from_slice(&output.stdout).expect("python environment probe emits JSON")
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len().saturating_sub(1))]
}

fn stats(values: &[f64]) -> Value {
    assert!(!values.is_empty());
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).expect("finite timing values"));
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    json!({
        "min": round3(sorted[0]),
        "p50": round3(percentile(&sorted, 0.5)),
        "max": round3(*sorted.last().unwrap()),
        "mean": round3(mean),
    })
}

#[test]
#[ignore = "needs a local CUDA GPU, pinned SSDLite320 weights in HR_LOCAL_DETECTOR_WEIGHTS, Pillow and torch/torchvision"]
fn real_gpu_bridge_spawns_once_and_detects_twice_on_the_same_child() {
    assert_eq!(
        std::env::var("HR_LOCAL_DETECTOR_RUN_GPU_TESTS").as_deref(),
        Ok("1"),
        "opt in explicitly: set HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1 and HR_LOCAL_DETECTOR_WEIGHTS to the external pinned .pth checkpoint"
    );
    let weights = std::env::var_os("HR_LOCAL_DETECTOR_WEIGHTS")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .expect("HR_LOCAL_DETECTOR_WEIGHTS must name the existing pinned SSDLite320 checkpoint (never downloaded by this test)");
    let pixels = write_synthetic_fixture();
    assert_eq!(pixels.len(), 640 * 480 * 4);
    assert_eq!(
        &pixels[3..4],
        &[255],
        "procedural fixture RGBA alpha is opaque"
    );

    let config = DetectorConfig::new(
        repo_path("tools/local_detector/detector_worker.py"),
        &weights,
    )
    .python_program(python_program())
    .with_vram_budget_mib(512)
    .with_timeouts_ms(180_000, 60_000);
    let spawn_started = Instant::now();
    let mut worker = match DetectorWorker::spawn(config, None) {
        Ok(worker) => worker,
        Err(error) => panic!("real CUDA detector worker must start through the bridge: {error:?}"),
    };
    let spawn_wall_ms = elapsed_ms(spawn_started.elapsed());
    let ready = worker.ready().clone();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["engine"], DETECTOR_ENGINE);
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["model_sha256"], MODEL_SHA256);
    assert_eq!(ready["classes_count"], 80);
    assert_eq!(ready["min_confidence"], 0.30);
    assert_eq!(ready["max_objects"], 32);
    assert_eq!(ready["vram"]["budget_mib"], 512);
    assert_eq!(ready["cpu_fallback"], false);
    let load_ms = ready["load_ms"].as_f64().expect("ready reports load_ms");
    assert!(load_ms > 0.0, "real model load time is reported: {load_ms}");

    let mut runs = Vec::new();
    for index in 0..RUNS {
        let generation = index + 1;
        let expires = wall_clock_ms() + 120_000;
        let request_id = format!("bridge-gpu-{index}");
        let request = DetectorRequest {
            request_id: &request_id,
            generation,
            expires_at_ms: expires,
            frame: DetectorFrame {
                width: 640,
                height: 480,
                rgba: &pixels,
            },
        };
        let started = Instant::now();
        let outcome = worker.detect(&request, None).unwrap_or_else(|error| {
            panic!("bridge GPU detect {index} failed on the real worker: {error:?}")
        });
        let wall_ms = elapsed_ms(started.elapsed());
        let payload = outcome
            .signal_payload()
            .unwrap_or_else(|| panic!("bridge GPU detect {index} was not Detected: {outcome:?}"));
        match &outcome {
            DetectorOutcome::Detected {
                request_id: got_id,
                generation: got_generation,
                expires_at_ms,
                width,
                height,
                objects,
                completed_at_ms,
                latency_ms,
                memory,
            } => {
                assert_eq!(got_id, &request_id);
                assert_eq!(*got_generation, generation);
                assert_eq!(*expires_at_ms, expires);
                assert_eq!((*width, *height), (640, 480));
                assert!(*completed_at_ms < expires, "completed inside validity");
                assert!(wall_clock_ms() < expires, "still in time on delivery");
                assert!(
                    latency_ms.is_finite() && *latency_ms >= 0.0,
                    "finite latency: {latency_ms}"
                );
                assert_eq!(memory.budget_mib, 512);
                assert!(
                    memory.peak_allocated_mib <= 512.05,
                    "peak within budget: {memory:?}"
                );
                assert!(
                    memory.reserved_mib <= 512.05,
                    "reserved within budget: {memory:?}"
                );
                assert!(
                    !objects.is_empty(),
                    "pinned synthetic fixture smoke expects at least one object"
                );
                assert!(
                    objects.len() <= 32,
                    "bridge already enforced max_objects; fake/real worker cap"
                );
                let mut previous = f64::INFINITY;
                for object in objects {
                    assert!(
                        (0.30..=1.0).contains(&object.confidence),
                        "real worker filters below min_confidence: {object:?}"
                    );
                    assert!(
                        object.confidence <= previous,
                        "confidence non-increasing: {objects:?}"
                    );
                    previous = object.confidence;
                    assert!(object.bbox.iter().all(|value| value.is_finite()));
                    let [x1, y1, x2, y2] = object.bbox;
                    assert!(
                        0.0 <= x1 && x1 < x2 && x2 <= 640.0,
                        "bbox x within frame: {object:?}"
                    );
                    assert!(
                        0.0 <= y1 && y1 < y2 && y2 <= 480.0,
                        "bbox y within frame: {object:?}"
                    );
                }
                let labels: Vec<&str> =
                    objects.iter().map(|object| object.label.as_str()).collect();
                assert!(
                    labels.contains(&"cell phone"),
                    "pinned synthetic fixture smoke: expected a cell phone detection, got {labels:?}; this is not a UI accuracy claim"
                );
                assert_eq!(payload["kind"], "detector.result");
                assert_eq!(payload["operator"], "local_detector.ssdlite320");
                assert_eq!(payload["generation"], generation);
                assert_eq!(payload["expires_at_ms"], expires);
                assert_eq!(payload["width"], 640);
                assert_eq!(payload["height"], 480);
                let payload_text = payload.to_string();
                assert!(
                    !payload_text.contains(&request_id),
                    "request_id never reaches the signal payload"
                );
                assert!(!payload_text.contains("base64") && !payload_text.contains("pixels"));
                let object_count = objects.len();
                runs.push(json!({
                    "run": index,
                    "generation": generation,
                    "wall_ms": wall_ms,
                    "latency_ms": round3(*latency_ms),
                    "completed_before_expiry": true,
                    "object_count": object_count,
                    "labels": labels,
                    "objects": objects.iter().map(|object| json!({
                        "label": object.label,
                        "confidence": object.confidence,
                        "bbox": object.bbox,
                    })).collect::<Vec<_>>(),
                    "memory": memory,
                }));
            }
            other => panic!("expected Detected, got {other:?}"),
        }
    }

    let wall_values: Vec<f64> = runs
        .iter()
        .map(|run| run["wall_ms"].as_f64().expect("wall_ms numeric"))
        .collect();
    let latency_values: Vec<f64> = runs
        .iter()
        .map(|run| run["latency_ms"].as_f64().expect("latency numeric"))
        .collect();
    let python_env = probe_python_environment();
    let evidence = json!({
        "evidence": "local_detector_rust_bridge_gpu_smoke",
        "protocol": 1,
        "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "generated_at_utc": python_env["generated_at_utc"],
        "scope": "One bridge spawn followed by two sequential bridge detections on the same child, using the procedural Pillow icon scene. Pipeline/schema smoke only; not UI accuracy, throughput, co-residency or a latency guarantee.",
        "fixture": {
            "description": "procedural 640x480 cartoon icon scene (basketball, smartphone, apple); raw pixels kept in memory only",
            "width": 640, "height": 480,
        },
        "environment": {
            "os": python_env["os"],
            "python": python_env["python"],
            "torch": ready["torch"],
            "cuda_runtime": ready["cuda"],
            "torchvision": ready["engine_version"],
            "torchvision_dist": ready["engine_dist_version"],
            "device_name": ready["device_name"],
        },
        "worker": ready,
        "runs": runs,
        "summary": {
            "spawn_count": 1,
            "runs_requested": RUNS,
            "runs_detected": RUNS,
            "respawn_between_requests": false,
            "spawn_wall_ms": spawn_wall_ms,
            "load_ms": load_ms,
            "warmup_ms": ready["warmup"]["ms"],
            "wall_ms_stats": stats(&wall_values),
            "latency_ms_stats": stats(&latency_values),
            "labels_seen": ["cell phone"],
            "note": "cell phone detection is a pipeline smoke on the procedural icon scene; other labels may be misclassified and no UI accuracy is claimed",
        },
    });
    let evidence_text = evidence.to_string();
    let weights_text = weights.to_string_lossy();
    assert!(
        !evidence_text.contains(weights_text.as_ref()),
        "evidence must not contain the weights path"
    );
    assert!(
        !evidence_text.to_ascii_lowercase().contains("base64"),
        "evidence is sanitized"
    );
    assert!(!evidence_text.contains("\"data\""), "no raw data field");
    assert!(!evidence_text.contains("\"image\""), "no image field");
    if let Some(path) = std::env::var_os("HR_LOCAL_DETECTOR_BRIDGE_EVIDENCE_OUT") {
        let path = PathBuf::from(path);
        let mut bytes =
            serde_json::to_vec_pretty(&evidence).expect("serialize bridge GPU evidence");
        bytes.push(b'\n');
        std::fs::write(&path, bytes)
            .expect("write sanitized evidence to HR_LOCAL_DETECTOR_BRIDGE_EVIDENCE_OUT");
    }
    println!("DETECTOR_BRIDGE_GPU_EVIDENCE_JSON={}", evidence);
    drop(worker);
}
