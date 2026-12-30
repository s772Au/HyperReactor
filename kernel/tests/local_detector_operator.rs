//! Local detector operator + Trigger/change_watch shared semantics (stage 3).
//!
//! The detector program in this file is a real in-process Program (Body::Thread)
//! registered through the public Host API. It reads the authorized changed
//! frame with ProgramCtx::change_frame(), sends that RGBA8 frame through the
//! independent Rust -> Python JSONL bridge (kernel/src/local_detector.rs), and
//! publishes either the bridge's validated structured result with
//! ProgramCtx::signal("detector.result", ...) or a bounded, non-sensitive
//! detector.failed shape. The Host owns scheduling, permission, frame-evidence
//! age and scene-generation checks at commit. This file is a test/example: it
//! does not register a production operator, does not enable any default and
//! changes no Host / Trigger / bridge production file.
//!
//! Deterministic tests use tools/local_detector/fake_detector_worker.py (real
//! Python child, same protocol, no torch/GPU/network/weights read). Scripted
//! frames, ManualClock and ScriptedTransport keep the Host loop offline.
//! The #[ignore] test at the bottom needs a local CUDA GPU, the external pinned
//! SSDLite320 checkpoint named by HR_LOCAL_DETECTOR_WEIGHTS and Pillow; it
//! renders a procedural scene in memory and commits no image or weight.
//!
//! Command (worktree root):
//!   cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features \
//!     --test local_detector_operator -- --test-threads=1 --nocapture

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{self, CaptureReply, DeviceMessage, Frame},
    change::NoiseFilter,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, FeedSpec, FeedWindow, FrameChangeSpec, LatestWindow, ProgramRef,
            Protocol, RenewMode, RpmClass, Scale, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    local_detector::{
        DETECTOR_ENGINE, DetectedObject, DetectorConfig, DetectorError, DetectorFrame,
        DetectorMemory, DetectorOutcome, DetectorRequest, DetectorWorker, MODEL_SHA256,
        wall_clock_ms,
    },
    obs::{EventKind, ObsEvent},
    programs::{Limits, Policy},
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const DETECTOR_PROGRAM: u64 = 0x0d01;
const RESULT_LISTENER_PROGRAM: u64 = 0x0d02;
const FAILED_LISTENER_PROGRAM: u64 = 0x0d03;
const DETECTOR_ENTRY: &str = "detect";
const LISTENER_ENTRY: &str = "listen";
const OPERATOR: &str = "local_detector.ssdlite320";
const DEFAULT_TTL_MS: u64 = 5_000;

/// Fixed objects produced by fake_detector_worker.py for a 64x48 frame at the
/// default min_confidence 0.30 and max_objects 32. They are deterministic test
/// fixtures, never model output and never a UI-accuracy claim.
const FAKE_OBJECTS: [(&str, f64, [f64; 4]); 5] = [
    ("cell phone", 0.91, [16.0, 7.0, 35.0, 32.0]),
    ("laptop", 0.74, [3.0, 4.0, 28.0, 24.0]),
    ("person", 0.61, [32.0, 2.0, 60.0, 45.0]),
    ("cup", 0.42, [38.0, 26.0, 54.0, 38.0]),
    ("book", 0.33, [6.0, 28.0, 22.0, 40.0]),
];

fn repo_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative)
}
fn fake_worker() -> PathBuf {
    repo_path("tools/local_detector/fake_detector_worker.py")
}
fn real_worker() -> PathBuf {
    repo_path("tools/local_detector/detector_worker.py")
}
/// The fake ignores --weights. Point it at a small tracked manifest file so no
/// test ever needs, reads or points at a real checkpoint. The real-GPU test
/// takes its checkpoint only from the external HR_LOCAL_DETECTOR_WEIGHTS env.
fn dummy_weights() -> PathBuf {
    repo_path("tools/local_detector/model-manifest.json")
}
fn python_program() -> std::ffi::OsString {
    std::env::var_os("HR_LOCAL_DETECTOR_PYTHON").unwrap_or_else(|| "python".into())
}

fn fake_config(extra: &[&str]) -> DetectorConfig {
    let mut config = DetectorConfig::new(fake_worker(), dummy_weights())
        .python_program(python_program())
        .with_vram_budget_mib(512)
        .with_timeouts_ms(15_000, 20_000);
    config.extra_args = extra.iter().map(|arg| (*arg).to_owned()).collect();
    config
}

fn unique_temp_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}.json", std::process::id()))
}

/// Fake worker flags for an in-flight test: write the start marker after the
/// request was validated, then sleep before answering. The marker is the
/// deterministic evidence that the detector worker is inside detect/defer.
fn marker_config(tag: &str, delay_ms: u64) -> (DetectorConfig, PathBuf) {
    let marker = unique_temp_path(tag);
    let _ = std::fs::remove_file(&marker);
    let delay = delay_ms.to_string();
    let marker_text = marker
        .to_str()
        .expect("temp marker path is valid UTF-8")
        .to_owned();
    let config = fake_config(&["--delay-ms", &delay, "--start-marker", &marker_text]);
    (config, marker)
}

fn wait_for_marker(path: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "fake worker start marker {} did not appear: {:?}",
            path.display(),
            path
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// OS-level liveness check used only by the cancellation test. None means the
/// check itself is unavailable on this platform, not that the process is gone.
fn process_is_alive(pid: u32) -> Option<bool> {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(text.contains(&format!("\"{pid}\"")))
    }
    #[cfg(not(windows))]
    {
        Some(Path::new(&format!("/proc/{pid}")).exists())
    }
}

fn wait_process_gone(pid: u32) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process_is_alive(pid) {
            Some(false) => return Some(false),
            None => return None,
            Some(true) if Instant::now() >= deadline => return Some(true),
            Some(true) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}

fn small_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/detector-app", 1, 1);
    info.viewport = adapter::Viewport {
        w: 64,
        h: 48,
        dpr: 1.0,
    };
    info
}

fn gpu_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/detector-fixture", 1, 1);
    info.viewport = adapter::Viewport {
        w: 640,
        h: 480,
        dpr: 1.0,
    };
    info
}

fn canvas() -> Vec<u8> {
    let mut out = vec![0u8; 64 * 48 * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[20, 40, 60, 255]);
    }
    out
}

fn paint(mut pixels: Vec<u8>, x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    for yy in y..y + h {
        for xx in x..x + w {
            let at = ((yy * 64 + xx) * 4) as usize;
            pixels[at..at + 4].copy_from_slice(&color);
        }
    }
    pixels
}

fn solid_frame(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&color);
    }
    out
}

fn reply_sized(pixels: &[u8], w: u32, h: u32) -> CaptureReply {
    CaptureReply {
        frame: Frame {
            w,
            h,
            format: "raw".to_owned(),
            bytes: pixels.to_vec(),
        },
        geometry: None,
        started_us: 0,
        finished_us: 0,
    }
}
fn reply(pixels: &[u8]) -> CaptureReply {
    reply_sized(pixels, 64, 48)
}

fn base_and_changed() -> (Vec<u8>, Vec<u8>) {
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    (canvas(), changed)
}

struct FrameSeen {
    sequence: u64,
    captured_us: u64,
    width: u32,
    height: u32,
    pixels_len: usize,
    encoded: bool,
    scene: u64,
}

struct DetectedRecord {
    request_id: String,
    generation: u64,
    expires_at_ms: u64,
    width: u32,
    height: u32,
    objects: Vec<DetectedObject>,
    completed_at_ms: u64,
    latency_ms: f64,
    memory: DetectorMemory,
    payload: Value,
}

struct ExpiredRecord {
    request_id: String,
    generation: u64,
    expires_at_ms: u64,
    reason: String,
    observed_at_ms: Option<u64>,
}

#[derive(Default)]
struct Trace {
    frames: Vec<FrameSeen>,
    issued_ms: Vec<u64>,
    worker_spawns: usize,
    detect_calls: usize,
    worker_ready: Option<Value>,
    detected: Vec<DetectedRecord>,
    expired: Vec<ExpiredRecord>,
    errors: Vec<DetectorError>,
    signals: Vec<(String, usize)>,
    signal_errors: Vec<String>,
    cancelled: bool,
    cancel_phase: Option<String>,
}

/// The detector.failed shape published by the example Program. Diagnostic text
/// is capped at 240 characters and keeps no control characters; the payload has
/// no frame bytes, weights path or worker internals. The explicit fallback
/// marker is only a statement of policy (no CPU retry, no implicit cloud call).
fn failed_payload(code: &str, message: &str, generation: u64, expires_at_ms: u64) -> Value {
    let message: String = message
        .chars()
        .filter(|ch| !ch.is_control())
        .take(240)
        .collect();
    json!({
        "kind": "detector.failed",
        "operator": OPERATOR,
        "code": code,
        "message": message,
        "generation": generation,
        "expires_at_ms": expires_at_ms,
        "cpu_fallback": false,
        "fallback": "explicit_cloud_only"
    })
}

fn emit_signal(ctx: &mut ProgramCtx, trace: &Arc<Mutex<Trace>>, name: &str, payload: Value) {
    match ctx.signal(name, payload) {
        Ok(delivered) => trace
            .lock()
            .unwrap()
            .signals
            .push((name.to_owned(), delivered)),
        Err(error) => trace
            .lock()
            .unwrap()
            .signal_errors
            .push(format!("{name}: {error:?}")),
    }
}

/// The real in-process detector Program (Body::Thread): the same public
/// ProgramCtx + stage-2 bridge surface a future operator would use, kept in a
/// test target so no production registration or default changes.
fn detector_body(
    cfg: DetectorConfig,
    ttl_ms: u64,
    stage: Arc<AtomicUsize>,
    trace: Arc<Mutex<Trace>>,
) -> Body {
    Body::Thread(Arc::new(
        move |ctx: &mut ProgramCtx| -> Result<(), String> {
            let frame = ctx
                .change_frame()
                .ok_or_else(|| "no authorized change frame".to_owned())?;
            {
                let mut trace = trace.lock().unwrap();
                trace.frames.push(FrameSeen {
                    sequence: frame.sequence,
                    captured_us: frame.captured_us,
                    width: frame.width,
                    height: frame.height,
                    pixels_len: frame.pixels.len(),
                    encoded: frame.encoded,
                    scene: frame.scene,
                });
            }
            stage.store(1, Ordering::SeqCst);
            let issued_ms = wall_clock_ms();
            let expires_at_ms = issued_ms.saturating_add(ttl_ms);
            trace.lock().unwrap().issued_ms.push(issued_ms);
            let request_id = format!("detector-{}", frame.sequence);
            let cancel = ctx.cancellation();
            let cancel_probe = || cancel.cancelled();
            trace.lock().unwrap().worker_spawns += 1;
            let mut worker = match DetectorWorker::spawn(cfg.clone(), Some(&cancel_probe)) {
                Ok(worker) => worker,
                Err(DetectorError::Cancelled) => {
                    let mut trace = trace.lock().unwrap();
                    trace.cancelled = true;
                    trace.cancel_phase = Some("spawn".to_owned());
                    trace.errors.push(DetectorError::Cancelled);
                    stage.store(3, Ordering::SeqCst);
                    return Ok(());
                }
                Err(error) => {
                    let failure = failed_payload(
                        error.code(),
                        &error.message(),
                        frame.sequence,
                        expires_at_ms,
                    );
                    trace.lock().unwrap().errors.push(error);
                    emit_signal(ctx, &trace, "detector.failed", failure);
                    stage.store(3, Ordering::SeqCst);
                    return Ok(());
                }
            };
            trace.lock().unwrap().worker_ready = Some(worker.ready().clone());
            let request = DetectorRequest {
                request_id: &request_id,
                generation: frame.sequence,
                expires_at_ms,
                frame: DetectorFrame {
                    width: frame.width,
                    height: frame.height,
                    rgba: &frame.pixels,
                },
            };
            trace.lock().unwrap().detect_calls += 1;
            let outcome = worker.detect(&request, Some(&cancel_probe));
            // Normal completion shuts the worker down; cancelled/timed-out calls
            // have already killed it inside the bridge. There is no retry/respawn.
            drop(worker);
            stage.store(2, Ordering::SeqCst);
            match &outcome {
                Ok(outcome) => match outcome {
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
                        let payload = outcome
                            .signal_payload()
                            .expect("a Detected outcome yields signal_payload");
                        trace.lock().unwrap().detected.push(DetectedRecord {
                            request_id: request_id.clone(),
                            generation: *generation,
                            expires_at_ms: *expires_at_ms,
                            width: *width,
                            height: *height,
                            objects: objects.clone(),
                            completed_at_ms: *completed_at_ms,
                            latency_ms: *latency_ms,
                            memory: memory.clone(),
                            payload: payload.clone(),
                        });
                        // The Host independently re-checks the frame evidence deadline,
                        // scene generation and live rights before any child round starts.
                        emit_signal(ctx, &trace, "detector.result", payload);
                    }
                    DetectorOutcome::Expired {
                        request_id,
                        generation,
                        expires_at_ms,
                        reason,
                        observed_at_ms,
                    } => {
                        let failure =
                            failed_payload("expired", reason, *generation, *expires_at_ms);
                        trace.lock().unwrap().expired.push(ExpiredRecord {
                            request_id: request_id.clone(),
                            generation: *generation,
                            expires_at_ms: *expires_at_ms,
                            reason: reason.clone(),
                            observed_at_ms: *observed_at_ms,
                        });
                        emit_signal(ctx, &trace, "detector.failed", failure);
                    }
                },
                Err(DetectorError::Cancelled) => {
                    let mut trace = trace.lock().unwrap();
                    trace.cancelled = true;
                    trace.cancel_phase = Some("detect".to_owned());
                    trace.errors.push(DetectorError::Cancelled);
                }
                Err(error) => {
                    let failure = failed_payload(
                        error.code(),
                        &error.message(),
                        frame.sequence,
                        expires_at_ms,
                    );
                    trace.lock().unwrap().errors.push(error.clone());
                    emit_signal(ctx, &trace, "detector.failed", failure);
                }
            }
            stage.store(3, Ordering::SeqCst);
            Ok(())
        },
    ))
}

type SignalSink = Arc<Mutex<Vec<(Option<Handle>, Option<Value>)>>>;

fn listener_body(sink: SignalSink) -> Body {
    Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        sink.lock()
            .unwrap()
            .push((ctx.sender(), ctx.args().cloned()));
        Ok(())
    }))
}

fn install(registry: &mut ProgramRegistry, id: u64, name: &str, body: Body) {
    let installed = registry.install(
        ProgramSpec::new(
            id,
            Limits {
                concurrency: 8.try_into().unwrap(),
                pending_per_trigger: 16.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: name.to_owned(),
            access: Access::Concurrent(8.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body,
        }),
    );
    assert!(installed, "program {id} installs");
}

/// Install the real detector Program plus the two downstream signal listeners.
fn programs_with_listeners(
    cfg: DetectorConfig,
    ttl_ms: u64,
    stage: Arc<AtomicUsize>,
    trace: Arc<Mutex<Trace>>,
    result_sink: SignalSink,
    failed_sink: SignalSink,
) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    install(
        &mut registry,
        DETECTOR_PROGRAM,
        DETECTOR_ENTRY,
        detector_body(cfg, ttl_ms, stage, trace),
    );
    install(
        &mut registry,
        RESULT_LISTENER_PROGRAM,
        LISTENER_ENTRY,
        listener_body(result_sink),
    );
    install(
        &mut registry,
        FAILED_LISTENER_PROGRAM,
        LISTENER_ENTRY,
        listener_body(failed_sink),
    );
    registry
}

fn detector_trigger(feed_id: u32, max_age_ms: u64) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::FrameChange;
    c.source.frame_change = Some(FrameChangeSpec {
        feed: feed_id,
        settle_ms: 0,
        max_wait_ms: 600,
        cooldown_ms: 100,
        noise_filter: NoiseFilter::Standard,
    });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef {
        id: DETECTOR_PROGRAM,
        version: None,
        function: DETECTOR_ENTRY.to_owned(),
    });
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "Local detector observation of the changed frame.".to_owned(),
        ..BlockSpec::default()
    }];
    c.capture.feeds = vec![FeedSpec {
        id: feed_id,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms,
            }),
            ..FeedWindow::default()
        },
        formats: vec!["raw".to_owned()],
        scale: Scale::Device,
        ..FeedSpec::default()
    }];
    c.schedule.max_inflight = Some(1);
    c.context.follow = false;
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn signal_program_trigger(program_id: u64, function: &str, signal: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: signal.to_owned(),
    });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef {
        id: program_id,
        version: None,
        function: function.to_owned(),
    });
    c.schedule.max_inflight = Some(1);
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

/// An explicitly configured cloud fallback LLM Trigger subscribing only to the
/// structured detector.failed signal. No network is opened by tests: the
/// ScriptedTransport records each request instead.
fn detector_cloud_fallback_trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: "detector.failed".to_owned(),
    });
    c.target.kind = TargetKind::Llm;
    c.target.program = None;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "Local detector failed. Decide an explicit next step from the structured failure only.".to_owned(),
            ..BlockSpec::default()
        },
        BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..BlockSpec::default()
        },
    ];
    c.schedule.max_inflight = Some(1);
    c.context.follow = false;
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c.capture.feeds.clear();
    c
}

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    transport: ScriptedTransport,
}

impl World {
    fn before_scene_with(
        info: adapter::SceneInfo,
        replies: Vec<CaptureReply>,
        transport: Option<ScriptedTransport>,
        programs: ProgramRegistry,
        cfg: HostConfig,
    ) -> Self {
        let device = Arc::new(RecordingDevice::new(info));
        for reply in replies {
            device.script_capture(reply);
        }
        let clock = Arc::new(ManualClock::new(NOW));
        let transport = transport.unwrap_or_else(|| {
            ScriptedTransport::repeating(vec![
                Step::Event(TransportEvent::TextDelta(
                    "local detector test transport idle".to_owned(),
                )),
                Step::Event(TransportEvent::Completed { usage: None }),
            ])
        });
        let mut deps = HostDeps::new(device.clone() as Arc<dyn adapter::Device>);
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(transport.clone()));
        deps.programs = programs;
        let host = Host::new(cfg, deps);
        Self {
            host,
            device,
            clock,
            transport,
        }
    }

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            let now = self.clock.advance(10 * MS);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn advance_ms(&mut self, ms: u64) {
        self.steps((ms / 10) as usize);
    }
    fn wait_at_now_for(&mut self, limit: Duration, observed: impl Fn(&Self) -> bool) {
        let now = self.clock.now();
        let deadline = Instant::now() + limit;
        loop {
            self.host.step(now);
            if observed(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "condition did not settle at {now}: {:?}",
                self.host.change_watch_stats()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn wait_at_now(&mut self, observed: impl Fn(&Self) -> bool) {
        self.wait_at_now_for(Duration::from_secs(10), observed);
    }
    fn changes(&self) -> Vec<Value> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter_map(|event| {
                if event.kind == EventKind::Other("frame.change".to_owned()) {
                    Some(event.data.clone())
                } else {
                    None
                }
            })
            .collect()
    }
}

fn world_small_with(
    replies: Vec<CaptureReply>,
    transport: Option<ScriptedTransport>,
    programs: ProgramRegistry,
    tools_enabled: bool,
    slots: usize,
) -> World {
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = tools_enabled;
    cfg.security.policy = open_policy();
    cfg.concurrency.slots = slots;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    cfg.capture.change.max_frame_bytes = 8 * 1024 * 1024;
    let mut world = World::before_scene_with(small_scene(), replies, transport, programs, cfg);
    world.advance_ms(50);
    world
}

fn world_small(
    replies: Vec<CaptureReply>,
    transport: Option<ScriptedTransport>,
    programs: ProgramRegistry,
) -> World {
    world_small_with(replies, transport, programs, false, 12)
}

/// Advance the real change_watch until the requested number of frame.change
/// decisions has been emitted; capture replies and the host clock move together.
fn advance_to_change(world: &mut World, count: u64) {
    for _ in 0..30 {
        world.clock.advance(50 * MS);
        world.wait_at_now(|w| {
            let stats = w.host.change_watch_stats();
            stats.requests == stats.replies
        });
        if world.host.change_watch_stats().emits == count {
            return;
        }
    }
    panic!(
        "missing change {count}: {:?}",
        world.host.change_watch_stats()
    );
}

/// Register the detector FrameChange Trigger (slot 0) and the detector.result
/// and detector.failed signal listeners (slots 2 and 3). All are Reactor,
/// Rights::ALL ordinary instances; no special privilege is used.
fn register_chain(world: &mut World, max_age_ms: u64) -> (Handle, Handle, Handle) {
    let source = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(detector_trigger(1, max_age_ms)),
            world.clock.now(),
        )
        .unwrap();
    let result_listener = world
        .host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_program_trigger(
                RESULT_LISTENER_PROGRAM,
                LISTENER_ENTRY,
                "detector.result",
            )),
            world.clock.now(),
        )
        .unwrap();
    let failed_listener = world
        .host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_program_trigger(
                FAILED_LISTENER_PROGRAM,
                LISTENER_ENTRY,
                "detector.failed",
            )),
            world.clock.now(),
        )
        .unwrap();
    (source, result_listener, failed_listener)
}

fn refused_events(world: &World, source: Handle) -> Vec<ObsEvent> {
    world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| {
            event.trigger == Some(source)
                && event.kind == EventKind::Other("intent.refused".to_owned())
        })
        .collect()
}

/// Listener-visible detector.result must contain exactly the bridge's scoped
/// schema and nothing from the frame, weights, worker or timing internals.
fn assert_detector_result_payload(payload: &Value, record: &DetectedRecord, emitted_seq: u64) {
    let keys: BTreeSet<&str> = payload
        .as_object()
        .expect("payload object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<&str> = [
        "kind",
        "operator",
        "generation",
        "expires_at_ms",
        "width",
        "height",
        "objects",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        keys, expected,
        "downstream sees only the scoped detector.result schema: {payload}"
    );
    assert_eq!(payload["kind"], "detector.result");
    assert_eq!(payload["operator"], OPERATOR);
    assert_eq!(payload["generation"], record.generation);
    assert_eq!(payload["generation"], emitted_seq);
    assert_eq!(payload["expires_at_ms"], record.expires_at_ms);
    assert_eq!(payload["width"], record.width);
    assert_eq!(payload["height"], record.height);
    let objects = payload["objects"].as_array().expect("objects array");
    assert_eq!(objects.len(), record.objects.len());
    for (index, item) in objects.iter().enumerate() {
        let keys: BTreeSet<&str> = item
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = ["label", "confidence", "bbox"].into_iter().collect();
        assert_eq!(keys, expected, "object {index} exact keys: {item}");
        assert_eq!(item["label"], record.objects[index].label);
        assert_eq!(item["confidence"], record.objects[index].confidence);
        assert_eq!(item["bbox"], json!(record.objects[index].bbox));
    }
    let flat = payload.to_string().to_ascii_lowercase();
    for forbidden in [
        "pixels",
        "base64",
        "rgba",
        "request_id",
        "label_id",
        "memory",
        "latency",
        "completed_at_ms",
        "timing",
        "weights",
        "path",
        "data",
        "raw",
        "image",
    ] {
        assert!(
            !flat.contains(&format!("\"{forbidden}\"")),
            "detector.result carries forbidden key {forbidden}: {flat}"
        );
    }
    assert!(
        !flat.contains(&format!("detector-{emitted_seq}")),
        "request_id value must not reach the payload: {flat}"
    );
}

/// detector.failed must be the bounded structured failure only: exact 8 keys,
/// a printable 240-char message, no raw frame, path, weight or worker identity.
fn assert_safe_failed_payload(
    payload: &Value,
    code: &str,
    generation: u64,
    expires_at_ms: u64,
    request_id: &str,
) {
    let keys: BTreeSet<&str> = payload
        .as_object()
        .expect("payload object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<&str> = [
        "kind",
        "operator",
        "code",
        "message",
        "generation",
        "expires_at_ms",
        "cpu_fallback",
        "fallback",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        keys, expected,
        "failed signal has the structured schema only: {payload}"
    );
    assert_eq!(payload["kind"], "detector.failed");
    assert_eq!(payload["operator"], OPERATOR);
    assert_eq!(payload["code"], code);
    assert_eq!(payload["generation"], generation);
    assert_eq!(payload["expires_at_ms"], expires_at_ms);
    assert_eq!(payload["cpu_fallback"], false);
    assert_eq!(payload["fallback"], "explicit_cloud_only");
    let message = payload["message"].as_str().expect("message is a string");
    assert!(!message.is_empty(), "diagnostic message is present");
    assert!(
        message.chars().count() <= 240,
        "diagnostic message capped at 240: {message:?}"
    );
    assert!(
        message.chars().all(|ch| !ch.is_control()),
        "diagnostic message has no control chars: {message:?}"
    );
    let flat = payload.to_string().to_ascii_lowercase();
    let expected_request_id = format!("detector-{generation}");
    assert_eq!(
        request_id, expected_request_id,
        "the test passes the Program's actual worker request_id"
    );
    assert!(
        !flat.contains(&request_id.to_ascii_lowercase()),
        "detector.failed must not leak the worker request_id value {request_id:?}: {flat}"
    );
    for forbidden in [
        "pixels",
        "base64",
        "rgba",
        "request_id",
        "label_id",
        "memory",
        "latency",
        "completed_at_ms",
        "weights",
        "path",
        "data",
        "raw",
        "image",
        "label",
        "confidence",
        "bbox",
        "objects",
    ] {
        assert!(
            !flat.contains(&format!("\"{forbidden}\"")),
            "detector.failed carries forbidden key {forbidden}: {flat}"
        );
    }
    for forbidden in [
        "\\\\",
        ":/",
        ".pth",
        "model-manifest",
        "ssdlite320_mobilenet",
        "tools/",
        "tools\\",
        "ivbor",
        "data:image",
    ] {
        assert!(
            !flat.contains(forbidden),
            "detector.failed leaks {forbidden:?}: {flat}"
        );
    }
}

// ---------------------------------------------------------------------------
// Deterministic Host / Trigger / fake worker integration tests.
// ---------------------------------------------------------------------------

#[test]
fn detector_failed_payload_bounds_and_strips_diagnostic_text() {
    // Helper-level boundary: even a long multi-line diagnostic is reduced to
    // printable text capped at 240 characters, with only the structured keys.
    let mut message = String::from("local detector failed\n\r\tdiagnostic: ");
    message.push_str(&"x".repeat(400));
    let payload = failed_payload("worker_internal", &message, 42, 1_234);
    assert_safe_failed_payload(&payload, "worker_internal", 42, 1_234, "detector-42");
    let text = payload["message"].as_str().unwrap();
    assert_eq!(
        text.chars().count(),
        240,
        "truncated at 240 characters: {}",
        text.chars().count()
    );
    assert!(text.chars().all(|ch| !ch.is_control()));
    assert!(
        text.starts_with("local detector faileddiagnostic: "),
        "control characters removed: {text:?}"
    );
}

#[test]
fn local_detector_change_triggers_in_process_program_and_result_reaches_signal_listener() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let registry = programs_with_listeners(
        fake_config(&[]),
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| {
        !result_sink.lock().unwrap().is_empty()
            && w.host.rounds().is_empty()
            && !w.host.programs_busy()
    });

    let changes = world.changes();
    assert_eq!(changes.len(), 1);
    let emitted_seq = changes[0]["frame_seq"].as_u64().unwrap();
    let epoch = world.host.scene().epoch;
    let trace = trace.lock().unwrap();
    assert!(trace.signal_errors.is_empty(), "{:?}", trace.signal_errors);
    assert_eq!(trace.signals, vec![("detector.result".to_owned(), 1)]);
    assert!(trace.errors.is_empty());
    assert!(trace.expired.is_empty());
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    assert_eq!(
        trace.frames.len(),
        1,
        "one authorized changed frame was read"
    );
    let seen = &trace.frames[0];
    assert_eq!(seen.sequence, emitted_seq);
    assert_eq!((seen.width, seen.height), (64, 48));
    assert_eq!(seen.pixels_len, 64 * 48 * 4);
    assert!(
        !seen.encoded,
        "changed sample is raw RGBA8, never encoded JPEG"
    );
    assert_eq!(seen.scene, epoch);
    assert_eq!(
        seen.captured_us,
        changes[0]["captured_us"].as_u64().unwrap()
    );

    assert_eq!(trace.detected.len(), 1, "one validated detection outcome");
    let result = &trace.detected[0];
    assert_eq!(result.request_id, format!("detector-{emitted_seq}"));
    assert_eq!(
        result.generation, emitted_seq,
        "generation echoes the authorized frame sequence"
    );
    assert_eq!(result.expires_at_ms, trace.issued_ms[0] + DEFAULT_TTL_MS);
    assert!(
        result.completed_at_ms < result.expires_at_ms,
        "completed strictly before the half-open expiry"
    );
    assert_eq!((result.width, result.height), (64, 48));
    assert!(result.latency_ms.is_finite() && result.latency_ms >= 0.0);
    assert_eq!(result.memory.budget_mib, 512);
    assert_eq!(result.objects.len(), FAKE_OBJECTS.len());
    for (object, (label, confidence, bbox)) in result.objects.iter().zip(FAKE_OBJECTS) {
        assert_eq!(object.label, label, "fake fixture label");
        assert!(
            (object.confidence - confidence).abs() < 1e-12,
            "fake confidence for {label}: {}",
            object.confidence
        );
        assert_eq!(object.bbox, bbox, "fake bbox for {label} scaled to 64x48");
    }
    assert!(
        result
            .objects
            .windows(2)
            .all(|pair| pair[0].confidence >= pair[1].confidence),
        "objects are non-increasing confidence: {:?}",
        result.objects
    );

    let ready = trace.worker_ready.as_ref().expect("ready line captured");
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["engine"], DETECTOR_ENGINE);
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["engine_version"], "fixture-fake");
    assert_eq!(ready["network"], "local_weights_only_downloads_disabled");
    assert_eq!(ready["cpu_fallback"], false);
    assert_eq!(ready["vram"]["budget_mib"], 512);

    let received = result_sink.lock().unwrap();
    assert_eq!(
        received.len(),
        1,
        "the detector.result listener ran exactly once"
    );
    assert_eq!(
        received[0].0,
        Some(source),
        "listener sees the detector Trigger handle as sender, not the Program"
    );
    let payload = received[0]
        .1
        .clone()
        .expect("listener received the signal payload");
    assert_eq!(
        payload, result.payload,
        "payload is exactly DetectorOutcome::signal_payload()"
    );
    assert_detector_result_payload(&payload, result, emitted_seq);
    assert!(
        failed_sink.lock().unwrap().is_empty(),
        "no detector.failed on a delivered success"
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(world.host.kernel().state(source).unwrap().fires(), 1);
    drop(received);
    drop(trace);

    assert!(
        world.transport.requests().is_empty(),
        "a local success must not touch the cloud transport"
    );
    assert!(
        world.device.acts().is_empty(),
        "observation only: no device action was sent"
    );
}

#[test]
fn slow_detector_result_is_refused_when_change_evidence_expires() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    // The fake worker answers after 300 ms real time; the Host frame evidence
    // is only valid for 300 ms on the injected ManualClock.
    let (cfg, marker) = marker_config("hr-local-detector-operator-host-expiry", 300);
    let registry = programs_with_listeners(
        cfg,
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, _failed_listener_handle) = register_chain(&mut world, 300);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let _marker = wait_for_marker(&marker);
    // The detector worker is still in flight. Let the changed-frame evidence
    // reach its half-open deadline on the Host clock while the local TTL is far.
    let expired_now = world.clock.advance(350 * MS);
    world.host.step(expired_now);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(
        trace.detected.len(),
        1,
        "the fake worker did answer with a validated result"
    );
    assert_eq!(
        trace.expired.len(),
        0,
        "local wall-clock TTL did not expire"
    );
    assert_eq!(
        trace.signals,
        vec![("detector.result".to_owned(), 0)],
        "the Host refused the stale commit"
    );
    assert!(trace.signal_errors.is_empty());
    assert!(
        result_sink.lock().unwrap().is_empty(),
        "the downstream result listener never started"
    );
    assert!(
        failed_sink.lock().unwrap().is_empty(),
        "a Host-refused commit is not a local worker failure"
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    let refused = refused_events(&world, source);
    assert_eq!(refused.len(), 1, "one refusal, no retry: {refused:?}");
    assert_eq!(refused[0].data["op"], "signal");
    assert_eq!(refused[0].data["reason"], "stale_frame_evidence");
    assert!(refused[0].data["seq"].is_u64());
    assert_eq!(
        refused[0].data.as_object().map(|data| data.len()),
        Some(3),
        "the refusal audit carries only seq/op/reason, never the signal payload: {:?}",
        refused[0].data
    );
    drop(trace);
    let _ = std::fs::remove_file(&marker);
    assert!(world.transport.requests().is_empty());
}

#[test]
fn detector_result_from_a_superseded_scene_generation_is_refused() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let (cfg, marker) = marker_config("hr-local-detector-operator-scene-stale", 300);
    let registry = programs_with_listeners(
        cfg,
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let _marker = wait_for_marker(&marker);
    assert!(
        trace.lock().unwrap().worker_ready.is_some(),
        "the worker completed its ready handshake before the scene moved"
    );
    let frame_seq_before_move = {
        let trace = trace.lock().unwrap();
        assert_eq!(
            trace.frames.len(),
            1,
            "one authorized frame read before the move"
        );
        trace.frames[0].sequence
    };
    let old_generation = world.host.scene().generation;
    let old_epoch = world.host.scene().epoch;
    let changes_before_move = world.changes();
    assert_eq!(
        changes_before_move.len(),
        1,
        "one change decision before the move"
    );
    assert_eq!(
        changes_before_move[0]["frame_seq"].as_u64(),
        Some(frame_seq_before_move)
    );
    assert_eq!(changes_before_move[0]["epoch"].as_u64(), Some(old_epoch));
    let old_round = world
        .host
        .rounds()
        .iter()
        .find(|round| round.source == source)
        .map(|round| round.id.get())
        .expect("the detector round that read the pre-move frame is active");
    // While the detector is in flight, the device reports a new scene identity.
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(old_epoch + 1),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/detector-scene-two"}),
    }));
    world.wait_at_now(|w| w.host.scene().generation > old_generation);
    assert_eq!(world.host.scene().epoch, old_epoch + 1);
    let scene_generation_after_move = world.host.scene().generation;
    assert!(
        scene_generation_after_move > old_generation,
        "the scene generation moved while the detector was in flight: {old_generation} -> {scene_generation_after_move}"
    );
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(
        trace.detected.len(),
        1,
        "the old-generation result was computed but cannot commit"
    );
    assert_eq!(trace.frames.len(), 1, "no fresh-generation frame was read");
    assert_eq!(
        trace.frames[0].sequence, frame_seq_before_move,
        "the result came from the frame read before the scene moved"
    );
    assert_eq!(
        trace.detected[0].generation, frame_seq_before_move,
        "the refused attempt echoes the old frame generation, not the moved scene generation"
    );
    assert_eq!(
        trace.detected[0].payload["generation"], frame_seq_before_move,
        "the old-generation payload was the one refused at commit"
    );
    assert_eq!(world.host.scene().generation, scene_generation_after_move);
    assert_eq!(trace.signals, vec![("detector.result".to_owned(), 0)]);
    assert!(trace.signal_errors.is_empty());
    assert!(
        result_sink.lock().unwrap().is_empty(),
        "the old-generation listener never started"
    );
    assert!(failed_sink.lock().unwrap().is_empty());
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    let refused = refused_events(&world, source);
    assert_eq!(
        refused.len(),
        1,
        "this source has exactly one refusal in total (not just one stale entry after filtering): {refused:?}"
    );
    let stale: Vec<_> = refused
        .iter()
        .filter(|event| event.data["reason"] == json!("stale_frame_evidence"))
        .collect();
    assert_eq!(
        stale.len(),
        1,
        "the only refusal for the old scene generation is stale_frame_evidence: {refused:?}"
    );
    assert_eq!(stale[0].trigger, Some(source));
    assert_eq!(
        stale[0].round,
        Some(old_round),
        "the refusal belongs to the round that read the pre-move frame (old scene generation)"
    );
    assert_eq!(stale[0].data["op"], "signal");
    assert!(stale[0].data["seq"].is_u64());
    assert_eq!(
        stale[0].data.as_object().map(|data| data.len()),
        Some(3),
        "the refusal audit carries only seq/op/reason, never the signal payload: {:?}",
        stale[0].data
    );
    drop(trace);
    let _ = std::fs::remove_file(&marker);
    assert!(world.transport.requests().is_empty());
}

#[test]
fn revoking_signal_mid_flight_blocks_the_detector_result_at_commit() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let (cfg, marker) = marker_config("hr-local-detector-operator-revoke-signal", 300);
    let registry = programs_with_listeners(
        cfg,
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let _marker = wait_for_marker(&marker);
    // Only the output grant is revoked while the worker is in flight. RUN, VIEW
    // and CAPTURE (the read gate of ProgramCtx::change_frame) stay granted.
    assert!(
        world
            .host
            .kernel_mut()
            .revoke(None, source, Rights::SIGNAL, |_, _, _| true),
        "revoke SIGNAL mid-flight"
    );
    assert!(!world.host.kernel().permits(source, Rights::SIGNAL));
    assert!(
        world.host.kernel().permits(source, Rights::RUN),
        "RUN stays granted"
    );
    assert!(
        world.host.kernel().permits(source, Rights::VIEW),
        "VIEW stays granted"
    );
    assert!(
        world.host.kernel().permits(source, Rights::CAPTURE),
        "CAPTURE stays granted"
    );
    assert!(
        world
            .host
            .kernel()
            .permits(source, Rights::RUN | Rights::VIEW | Rights::CAPTURE),
        "the change_frame read gate remains satisfied"
    );
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert_eq!(
        trace.detected.len(),
        1,
        "detection completed; only the Host commit right was withdrawn"
    );
    assert_eq!(
        trace.signals,
        vec![("detector.result".to_owned(), 0)],
        "a revoked sender delivers to zero subscribers"
    );
    assert!(trace.signal_errors.is_empty());
    assert!(
        result_sink.lock().unwrap().is_empty(),
        "the revoked commit never woke the listener"
    );
    assert!(failed_sink.lock().unwrap().is_empty());
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    let refused = refused_events(&world, source);
    assert!(
        refused.is_empty(),
        "the kernel program_signal gate returns zero children for the missing SIGNAL grant; it emits no stale-evidence audit event: {refused:?}"
    );
    drop(trace);
    let _ = std::fs::remove_file(&marker);
    assert!(world.transport.requests().is_empty());
}

#[test]
fn local_detector_ttl_expiry_discards_objects_and_emits_only_a_safe_failed_signal() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let ttl_ms = 2_000;
    let marker = unique_temp_path("hr-local-detector-operator-ttl");
    let _ = std::fs::remove_file(&marker);
    // The fake computes a valid ok response and holds it for 2.6 s without
    // rechecking expiry. The local wall-clock TTL ends at 2 s, so the bridge
    // must discard the held objects and return Expired.
    let cfg = fake_config(&[
        "--hold-result-ms",
        "2600",
        "--start-marker",
        marker.to_str().unwrap(),
    ]);
    let registry = programs_with_listeners(
        cfg,
        ttl_ms,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    // The Host frame stays fresh long enough that only the local TTL is at play.
    let (source, result_listener_handle, failed_listener_handle) =
        register_chain(&mut world, 10_000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    let marker_json = wait_for_marker(&marker);
    let frame_seq = trace.lock().unwrap().frames[0].sequence;
    assert_eq!(
        marker_json["request_id"].as_str(),
        Some(format!("detector-{frame_seq}").as_str())
    );
    assert_eq!(marker_json["generation"].as_u64(), Some(frame_seq));
    assert_eq!(
        marker_json["expires_at_ms"].as_u64().unwrap(),
        trace.lock().unwrap().issued_ms[0] + ttl_ms
    );
    assert_eq!(marker_json["mode"].as_str(), Some("ok"));
    world.wait_at_now_for(Duration::from_secs(10), |_| {
        stage.load(Ordering::SeqCst) == 3
    });
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let trace = trace.lock().unwrap();
    assert!(
        trace.detected.is_empty(),
        "expired objects are discarded, never published"
    );
    assert_eq!(trace.expired.len(), 1);
    let expired = &trace.expired[0];
    assert_eq!(expired.request_id, format!("detector-{frame_seq}"));
    assert_eq!(expired.generation, frame_seq);
    assert_eq!(expired.expires_at_ms, trace.issued_ms[0] + ttl_ms);
    assert_eq!(
        expired.reason, "expired_on_delivery",
        "the held ok result arrived after the half-open TTL"
    );
    assert!(expired.observed_at_ms.unwrap() >= expired.expires_at_ms);
    assert_eq!(trace.signals, vec![("detector.failed".to_owned(), 1)]);
    assert!(trace.signal_errors.is_empty());
    assert!(trace.errors.is_empty());
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    assert!(result_sink.lock().unwrap().is_empty());
    let received = failed_sink.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0]
        .1
        .clone()
        .expect("failed listener received a payload");
    assert_safe_failed_payload(
        &payload,
        "expired",
        frame_seq,
        trace.issued_ms[0] + ttl_ms,
        &format!("detector-{frame_seq}"),
    );
    assert_eq!(payload["message"], "expired_on_delivery");
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    drop(received);
    drop(trace);
    let _ = std::fs::remove_file(&marker);
    assert!(
        world.transport.requests().is_empty(),
        "an expired local result triggers no cloud request"
    );
    assert_eq!(
        world.host.change_watch_stats().emits,
        1,
        "no automatic retry of the change"
    );
}

#[test]
fn local_detector_worker_reported_expiry_emits_failed_without_result() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let registry = programs_with_listeners(
        fake_config(&["--expire-after-inference"]),
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let emitted_seq = {
        let changes = world.changes();
        assert_eq!(changes.len(), 1);
        changes[0]["frame_seq"].as_u64().unwrap()
    };
    let trace = trace.lock().unwrap();
    assert!(
        trace.detected.is_empty(),
        "a worker-reported expired outcome has no objects and no result signal"
    );
    assert_eq!(trace.expired.len(), 1);
    let expired = &trace.expired[0];
    assert_eq!(expired.generation, emitted_seq);
    assert_eq!(expired.expires_at_ms, trace.issued_ms[0] + DEFAULT_TTL_MS);
    assert_eq!(expired.reason, "expired_after_inference");
    assert!(expired.observed_at_ms.unwrap() >= expired.expires_at_ms);
    assert!(trace.errors.is_empty());
    assert_eq!(trace.signals, vec![("detector.failed".to_owned(), 1)]);
    assert!(trace.signal_errors.is_empty());
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    assert!(result_sink.lock().unwrap().is_empty());
    let received = failed_sink.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0]
        .1
        .clone()
        .expect("failed listener received a payload");
    assert_safe_failed_payload(
        &payload,
        "expired",
        emitted_seq,
        trace.issued_ms[0] + DEFAULT_TTL_MS,
        &format!("detector-{emitted_seq}"),
    );
    assert_eq!(payload["message"], "expired_after_inference");
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    drop(received);
    drop(trace);
    assert!(world.transport.requests().is_empty());
}

#[test]
fn local_detector_refusal_emits_only_a_safe_failed_signal_without_cloud_or_retry() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let registry = programs_with_listeners(
        fake_config(&["--mode", "refuse", "--refuse-code", "cuda_oom"]),
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let emitted_seq = {
        let changes = world.changes();
        assert_eq!(changes.len(), 1);
        changes[0]["frame_seq"].as_u64().unwrap()
    };
    let trace = trace.lock().unwrap();
    assert!(trace.detected.is_empty());
    assert!(trace.expired.is_empty());
    assert_eq!(trace.errors.len(), 1);
    let error = &trace.errors[0];
    assert_eq!(error.code(), "cuda_oom");
    assert!(
        matches!(error, DetectorError::Refused { code, .. } if code == "cuda_oom"),
        "{error:?}"
    );
    assert!(
        error.is_resource_refusal(),
        "CUDA OOM is classified as an explicit resource refusal"
    );
    assert!(
        error
            .message()
            .contains("deterministic fake local detector refusal")
    );
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    assert!(
        trace.worker_ready.is_some(),
        "the worker had announced ready before refusing"
    );
    assert_eq!(trace.signals, vec![("detector.failed".to_owned(), 1)]);
    assert!(trace.signal_errors.is_empty());
    assert!(
        result_sink.lock().unwrap().is_empty(),
        "a refusal never publishes detector.result"
    );
    let received = failed_sink.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0]
        .1
        .clone()
        .expect("failed listener received a payload");
    let expires = trace.issued_ms[0] + DEFAULT_TTL_MS;
    assert_safe_failed_payload(
        &payload,
        "cuda_oom",
        emitted_seq,
        expires,
        &format!("detector-{emitted_seq}"),
    );
    let expected_message: String = error
        .message()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(240)
        .collect();
    assert_eq!(payload["message"].as_str(), Some(expected_message.as_str()));
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    drop(received);
    drop(trace);
    assert!(
        world.transport.requests().is_empty(),
        "without a configured fallback there is zero cloud request"
    );
    assert_eq!(
        world.host.change_watch_stats().emits,
        1,
        "one change, one attempt: no silent retry"
    );
    assert_eq!(world.host.kernel().state(source).unwrap().fires(), 1);
}

#[test]
fn local_detector_startup_refusal_emits_only_a_safe_failed_signal() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let registry = programs_with_listeners(
        fake_config(&["--startup-refuse-code", "cuda_unavailable"]),
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());

    let emitted_seq = {
        let changes = world.changes();
        assert_eq!(changes.len(), 1);
        changes[0]["frame_seq"].as_u64().unwrap()
    };
    let trace = trace.lock().unwrap();
    assert!(trace.detected.is_empty());
    assert!(trace.expired.is_empty());
    assert!(
        trace.worker_ready.is_none(),
        "startup refused before any ready line"
    );
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(
        trace.detect_calls, 0,
        "no detect request was ever dispatched"
    );
    assert_eq!(trace.errors.len(), 1);
    let error = &trace.errors[0];
    assert_eq!(error.code(), "cuda_unavailable");
    assert!(
        matches!(error, DetectorError::StartupRefused { code, .. } if code == "cuda_unavailable"),
        "{error:?}"
    );
    assert!(
        error.is_resource_refusal(),
        "missing CUDA is classified as an explicit startup refusal"
    );
    assert!(error.message().contains("refused to start"));
    assert!(
        error
            .message()
            .contains("deterministic fake startup refusal")
    );
    assert_eq!(trace.signals, vec![("detector.failed".to_owned(), 1)]);
    assert!(trace.signal_errors.is_empty());
    assert!(result_sink.lock().unwrap().is_empty());
    let received = failed_sink.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0]
        .1
        .clone()
        .expect("failed listener received a payload");
    let expires = trace.issued_ms[0] + DEFAULT_TTL_MS;
    assert_safe_failed_payload(
        &payload,
        "cuda_unavailable",
        emitted_seq,
        expires,
        &format!("detector-{emitted_seq}"),
    );
    let expected_message: String = error
        .message()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(240)
        .collect();
    assert_eq!(payload["message"].as_str(), Some(expected_message.as_str()));
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    drop(received);
    drop(trace);
    assert!(
        world.transport.requests().is_empty(),
        "a startup refusal triggers no cloud request"
    );
    assert_eq!(
        world.host.change_watch_stats().emits,
        1,
        "no automatic respawn or retry"
    );
}

#[test]
fn detector_failed_only_wakes_an_explicitly_configured_cloud_fallback() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    install(
        &mut registry,
        DETECTOR_PROGRAM,
        DETECTOR_ENTRY,
        detector_body(
            fake_config(&["--mode", "refuse", "--refuse-code", "cuda_oom"]),
            DEFAULT_TTL_MS,
            stage.clone(),
            trace.clone(),
        ),
    );
    install(
        &mut registry,
        RESULT_LISTENER_PROGRAM,
        LISTENER_ENTRY,
        listener_body(result_sink.clone()),
    );
    let transport = ScriptedTransport::repeating(vec![
        Step::Event(TransportEvent::TextDelta(
            "explicit detector fallback reply".to_owned(),
        )),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]);
    let mut world = world_small(replies, Some(transport), registry);
    let _source = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(detector_trigger(1, 1000)),
            world.clock.now(),
        )
        .unwrap();
    let _result_listener = world
        .host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_program_trigger(
                RESULT_LISTENER_PROGRAM,
                LISTENER_ENTRY,
                "detector.result",
            )),
            world.clock.now(),
        )
        .unwrap();
    // The only consumer of detector.failed here is this explicitly configured
    // cloud fallback LLM Trigger; no implicit cloud path exists elsewhere.
    let fallback = world
        .host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(detector_cloud_fallback_trigger()),
            world.clock.now(),
        )
        .unwrap();

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 3);
    world.wait_at_now_for(Duration::from_secs(5), |w| {
        w.transport.requests().len() == 1 && w.host.rounds().is_empty() && !w.host.programs_busy()
    });

    let trace = trace.lock().unwrap();
    assert!(trace.detected.is_empty());
    assert!(trace.expired.is_empty());
    assert_eq!(trace.errors.len(), 1);
    assert_eq!(trace.errors[0].code(), "cuda_oom");
    assert_eq!(
        trace.signals,
        vec![("detector.failed".to_owned(), 1)],
        "only the configured fallback subscribed"
    );
    assert!(trace.signal_errors.is_empty());
    assert!(
        result_sink.lock().unwrap().is_empty(),
        "the result listener is never woken by a refusal"
    );
    drop(trace);

    let requests = world.transport.requests();
    assert_eq!(
        requests.len(),
        1,
        "exactly one cloud request, explicitly triggered by detector.failed"
    );
    let request_text = serde_json::to_string(&json!({
        "model": &requests[0].model,
        "provider": &requests[0].provider,
        "input": &requests[0].input,
        "tools": &requests[0].tools,
        "instructions": &requests[0].instructions,
    }))
    .unwrap();
    assert!(
        request_text.contains("cuda_oom"),
        "the fallback sees the typed local failure: {request_text}"
    );
    assert!(request_text.contains("Local detector failed"));
    assert!(request_text.contains("cpu_fallback") && request_text.contains("explicit_cloud_only"));
    assert!(request_text.contains("deterministic fake local detector refusal"));
    for forbidden in [
        "input_image",
        "image_url",
        "base64",
        "iVBOR",
        "rgba8",
        "data:image",
        "model-manifest",
    ] {
        assert!(
            !request_text.contains(forbidden),
            "the fallback prompt must not leak raw frame bytes or weights: {forbidden}"
        );
    }
    assert_eq!(world.host.kernel().state(fallback).unwrap().fires(), 1);
    assert_eq!(
        world.host.change_watch_stats().emits,
        1,
        "no retry after the explicit fallback"
    );
}

#[test]
fn revoking_run_mid_flight_cancels_ctx_and_kills_the_detector_worker_without_a_signal() {
    let (base, changed) = base_and_changed();
    let mut replies = vec![reply(&base); 4];
    replies.extend(vec![reply(&changed); 80]);
    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let marker = unique_temp_path("hr-local-detector-operator-cancel");
    let _ = std::fs::remove_file(&marker);
    // The fake worker sleeps five seconds after validating the detect request.
    // It writes the marker right before sleeping, so cancellation hits a ready
    // worker already inside detect, not spawn or the ready handshake.
    let cfg = fake_config(&[
        "--mode",
        "ok",
        "--delay-ms",
        "5000",
        "--start-marker",
        marker.to_str().unwrap(),
    ]);
    let registry = programs_with_listeners(
        cfg,
        DEFAULT_TTL_MS,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );
    let mut world = world_small(replies, None, registry);
    let (source, result_listener_handle, failed_listener_handle) = register_chain(&mut world, 1000);

    advance_to_change(&mut world, 1);
    world.wait_at_now(|_| stage.load(Ordering::SeqCst) == 1);
    world.wait_at_now_for(Duration::from_secs(15), |_| {
        marker.exists() && trace.lock().unwrap().worker_ready.is_some()
    });
    let marker_json = wait_for_marker(&marker);
    let marker_pid = u32::try_from(marker_json["pid"].as_u64().expect("marker has numeric pid"))
        .expect("pid fits u32");
    let frame_seq = trace.lock().unwrap().frames[0].sequence;
    assert_eq!(
        marker_json["request_id"].as_str(),
        Some(format!("detector-{frame_seq}").as_str())
    );
    assert_eq!(marker_json["generation"].as_u64(), Some(frame_seq));
    assert_eq!(marker_json["delay_ms"].as_u64(), Some(5_000));
    assert_eq!(marker_json["mode"].as_str(), Some("ok"));
    let marker_ms = marker_json["started_at_ms"]
        .as_u64()
        .expect("marker has started_at_ms");
    assert!(
        wall_clock_ms() < marker_ms + 5_000,
        "cancel decision happens while the five-second sleep is pending"
    );
    assert_eq!(
        stage.load(Ordering::SeqCst),
        1,
        "the program is inside detect waiting for the sleeping worker"
    );
    assert_eq!(
        trace.lock().unwrap().cancel_phase,
        None,
        "no cancellation was consumed during spawn/handshake"
    );
    assert!(
        trace.lock().unwrap().worker_ready.is_some(),
        "the worker completed its ready handshake before control"
    );
    assert_eq!(
        process_is_alive(marker_pid),
        Some(true),
        "the fake worker PID {marker_pid} is alive and sleeping before cancellation"
    );
    let active_round = world
        .host
        .rounds()
        .iter()
        .find(|round| round.source == source)
        .map(|round| round.id.get())
        .expect("detector round is active");
    let started = Instant::now();
    // Taking RUN away cancels the round's cancellation token; the example
    // Program polls it through DetectorWorker::detect(Some(&cancel_probe)).
    assert!(
        world
            .host
            .kernel_mut()
            .revoke(None, source, Rights::RUN, |_, _, _| true),
        "revoke RUN mid-flight"
    );
    world.wait_at_now_for(Duration::from_secs(5), |_| {
        stage.load(Ordering::SeqCst) == 3
    });
    let cancel_elapsed = started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_secs(2),
        "cancellation must kill the sleeping in-flight detector worker far sooner than its 5 s sleep, took {cancel_elapsed:?}"
    );
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());
    let pid_gone = wait_process_gone(marker_pid);
    assert_eq!(
        pid_gone,
        Some(false),
        "worker PID {marker_pid} must have exited after cancellation"
    );
    eprintln!(
        "detector_cancel: worker pid {marker_pid} was ready and sleeping; revoke RUN settled in {cancel_elapsed:?}; pid_alive_after={pid_gone:?}"
    );

    let trace = trace.lock().unwrap();
    assert!(
        trace.cancelled,
        "ProgramCtx cancellation reached the bridge while detect was in flight"
    );
    assert_eq!(
        trace.cancel_phase.as_deref(),
        Some("detect"),
        "cancellation came from the in-flight detect, not spawn/handshake"
    );
    assert_eq!(trace.errors.len(), 1);
    assert!(
        matches!(trace.errors[0], DetectorError::Cancelled),
        "{:?}",
        trace.errors[0]
    );
    assert!(
        trace.detected.is_empty(),
        "no late or fabricated detector result exists"
    );
    assert!(trace.expired.is_empty());
    assert!(
        trace.signals.is_empty(),
        "no detector.result or detector.failed signal was attempted after cancellation"
    );
    assert!(trace.signal_errors.is_empty());
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    assert!(result_sink.lock().unwrap().is_empty());
    assert!(failed_sink.lock().unwrap().is_empty());
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    drop(trace);

    let events = world.host.bus().snapshot(0);
    let cancelled: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::ProgramCancelled && event.trigger == Some(source))
        .map(|event| event.round)
        .collect();
    assert_eq!(
        cancelled,
        vec![Some(active_round)],
        "the slow detector round reports ProgramCancelled"
    );
    assert!(events.iter().any(|event| event.kind == EventKind::RoundAborted && event.round == Some(active_round)));
    assert!(
        world.transport.requests().is_empty(),
        "cancellation opens no cloud fallback"
    );
    let _ = std::fs::remove_file(&marker);
}

// ---------------------------------------------------------------------------
// Optional real-GPU evidence. Ignored by default: needs CUDA, pinned external
// weights, torch/torchvision and Pillow. Run only with:
//   HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1
//   HR_LOCAL_DETECTOR_WEIGHTS=<external-cache>/torch/hub/checkpoints/ssdlite320_mobilenet_v3_large_coco-a79551df.pth
//   cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features \
//     --test local_detector_operator -- --ignored --test-threads=1 --nocapture
// ---------------------------------------------------------------------------

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()))
}

/// Render the repository's procedural 640x480 icon fixture with Pillow into an
/// external temp directory, read its RGBA8 bytes into memory, then delete it.
/// No user screen is captured; no image or weight is written into the repo.
fn write_synthetic_fixture() -> Vec<u8> {
    let out_dir = unique_temp_dir("hr-local-detector-operator-fixture");
    let _ = std::fs::remove_dir_all(&out_dir);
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

#[test]
#[ignore = "needs a local CUDA GPU, pinned SSDLite320 weights in HR_LOCAL_DETECTOR_WEIGHTS, Pillow and torch/torchvision"]
fn real_gpu_detector_operator_delivers_structured_result_for_synthetic_change_frame() {
    assert_eq!(
        std::env::var("HR_LOCAL_DETECTOR_RUN_GPU_TESTS").as_deref(),
        Ok("1"),
        "opt in explicitly: set HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1 and HR_LOCAL_DETECTOR_WEIGHTS to the external pinned .pth checkpoint"
    );
    let weights = std::env::var_os("HR_LOCAL_DETECTOR_WEIGHTS")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .expect("HR_LOCAL_DETECTOR_WEIGHTS must name the existing pinned SSDLite320 checkpoint (never downloaded by this test)");
    let fixture = write_synthetic_fixture();
    assert_eq!(fixture.len(), 640 * 480 * 4);
    assert_eq!(
        &fixture[3..4],
        &[255],
        "procedural fixture RGBA alpha is opaque"
    );
    let baseline = solid_frame(640, 480, [12, 24, 36, 255]);
    let mut replies = vec![reply_sized(&baseline, 640, 480); 4];
    replies.extend(vec![reply_sized(&fixture, 640, 480); 120]);

    let stage = Arc::new(AtomicUsize::new(0));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let result_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let failed_sink: SignalSink = Arc::new(Mutex::new(Vec::new()));
    let ttl_ms = 120_000;
    let real_cfg = DetectorConfig::new(real_worker(), &weights)
        .python_program(python_program())
        .with_vram_budget_mib(512)
        .with_timeouts_ms(180_000, 60_000);
    let registry = programs_with_listeners(
        real_cfg,
        ttl_ms,
        stage.clone(),
        trace.clone(),
        result_sink.clone(),
        failed_sink.clone(),
    );

    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    cfg.security.policy = open_policy();
    cfg.concurrency.slots = 12;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    cfg.capture.change.max_frame_bytes = 32 * 1024 * 1024;
    let mut world = World::before_scene_with(gpu_scene(), replies, None, registry, cfg);
    world.advance_ms(50);
    let (source, result_listener_handle, failed_listener_handle) =
        register_chain(&mut world, 120_000);

    advance_to_change(&mut world, 1);
    let started = Instant::now();
    // Cold Python + torch import plus model load can take several seconds (and
    // historically much longer on a busy or cold machine); the healthy-path
    // fixture gets a 120 s wall-clock validity and matching host frame age.
    world.wait_at_now_for(Duration::from_secs(180), |_| {
        stage.load(Ordering::SeqCst) == 3
    });
    let stage_elapsed = started.elapsed();
    world.wait_at_now_for(Duration::from_secs(10), |w| {
        !result_sink.lock().unwrap().is_empty()
            && w.host.rounds().is_empty()
            && !w.host.programs_busy()
    });

    let changes = world.changes();
    assert_eq!(changes.len(), 1);
    let emitted_seq = changes[0]["frame_seq"].as_u64().unwrap();
    let trace = trace.lock().unwrap();
    assert!(trace.signal_errors.is_empty(), "{:?}", trace.signal_errors);
    assert_eq!(trace.signals, vec![("detector.result".to_owned(), 1)]);
    assert!(trace.errors.is_empty(), "{:?}", trace.errors);
    assert!(trace.expired.is_empty());
    assert_eq!(trace.worker_spawns, 1);
    assert_eq!(trace.detect_calls, 1);
    let ready = trace
        .worker_ready
        .as_ref()
        .expect("real worker ready line captured");
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["engine"], DETECTOR_ENGINE);
    assert_eq!(ready["device"], "cuda:0");
    assert_eq!(ready["model_sha256"], MODEL_SHA256);
    assert_eq!(ready["classes_count"], 80);
    assert_eq!(ready["min_confidence"], 0.30);
    assert_eq!(ready["cpu_fallback"], false);
    assert_eq!(ready["vram"]["budget_mib"], 512);
    assert!(ready["load_ms"].as_f64().unwrap_or(0.0) > 0.0);

    assert_eq!(trace.detected.len(), 1);
    let result = &trace.detected[0];
    assert_eq!(result.request_id, format!("detector-{emitted_seq}"));
    assert_eq!(result.generation, emitted_seq);
    assert_eq!(result.expires_at_ms, trace.issued_ms[0] + ttl_ms);
    assert!(
        result.completed_at_ms < result.expires_at_ms,
        "completed inside validity"
    );
    assert_eq!((result.width, result.height), (640, 480));
    assert!(result.latency_ms.is_finite() && result.latency_ms >= 0.0);
    assert!(
        result.memory.peak_allocated_mib > 0.0 && result.memory.peak_allocated_mib <= 512.05,
        "{:?}",
        result.memory
    );
    assert!(result.memory.reserved_mib <= 512.05, "{:?}", result.memory);
    assert!(
        !result.objects.is_empty(),
        "pinned synthetic fixture smoke expects at least one object"
    );
    assert!(result.objects.len() <= 32);
    let mut previous = f64::INFINITY;
    for object in &result.objects {
        assert!(
            (0.30..=1.0).contains(&object.confidence),
            "real worker filters below min_confidence: {object:?}"
        );
        assert!(
            object.confidence <= previous,
            "confidence non-increasing: {:?}",
            result.objects
        );
        previous = object.confidence;
        let [x1, y1, x2, y2] = object.bbox;
        assert!(x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite());
        assert!(
            0.0 <= x1 && x1 < x2 && x2 <= 640.0,
            "bbox x within frame: {object:?}"
        );
        assert!(
            0.0 <= y1 && y1 < y2 && y2 <= 480.0,
            "bbox y within frame: {object:?}"
        );
    }
    let labels: Vec<&str> = result
        .objects
        .iter()
        .map(|object| object.label.as_str())
        .collect();
    assert!(
        labels.contains(&"cell phone"),
        "pinned synthetic fixture smoke: expected a cell phone detection, got {labels:?}; this is not a UI accuracy claim"
    );

    let received = result_sink.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, Some(source));
    let payload = received[0]
        .1
        .clone()
        .expect("listener received the signal payload");
    assert_eq!(
        payload, result.payload,
        "payload is exactly the bridge signal_payload()"
    );
    assert_detector_result_payload(&payload, result, emitted_seq);
    assert!(failed_sink.lock().unwrap().is_empty());
    assert_eq!(
        world
            .host
            .kernel()
            .state(result_listener_handle)
            .unwrap()
            .fires(),
        1
    );
    assert_eq!(
        world
            .host
            .kernel()
            .state(failed_listener_handle)
            .unwrap()
            .fires(),
        0
    );
    eprintln!(
        "real_gpu_detector_operator: generation={emitted_seq} objects={} labels={labels:?} latency_ms={:.3} memory_peak_mib={:.2} stage_elapsed_ms={:.1}",
        result.objects.len(),
        result.latency_ms,
        result.memory.peak_allocated_mib,
        stage_elapsed.as_secs_f64() * 1000.0
    );
    drop(received);
    drop(trace);
    assert!(
        world.transport.requests().is_empty(),
        "no cloud call for a local GPU success"
    );
    assert!(
        world.device.acts().is_empty(),
        "observation only: no device action was sent"
    );
}
