//! A local OCR-style specialist program reads an authorized ROI frame,
//! decodes a small synthetic 3x5 digit font from the actual pixels, and wakes
//! a real downstream model Trigger with only its structured result. The cases
//! check provenance and freshness in the next model request, zero raw image
//! input to the model, and that revoking VIEW/SIGNAL or cancelling the slow
//! program withholds late results from the downstream Trigger and device.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::ActOp,
    checkpoint::DeviceOutcome,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow,
            Policy as QueuePolicy, ProgramRef, Protocol, Roi as ConfigRoi, SignalSpec,
            SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::{ArchiveMode, CheckpointMode, HostConfig},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    media::frame::StoredFrame,
    programs::{Limits, Policy as ProgramPolicy},
    roi::Roi,
    transport::{
        testing::{ScriptedTransport, Step},
        TransportEvent,
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use test_security_policy::open_policy;

const NOW: u64 = 1_000_000;
const LATEST_MAX_AGE_MS: u64 = 60_000;
const SIGNAL: &str = "local.ocr.result";
const FRAME_X: usize = 32;
const FRAME_Y: usize = 24;
const ROI_W: u32 = 21;
const ROI_H: u32 = 15;
const SCALE: usize = 3;
const CELL: usize = 3;
const CELL_GAP: usize = 3;

fn program_limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

/// A compact 3x5 bitmap font. The local specialist matches ink cells from the
/// cropped frame against these rows; no metadata or hidden JSON tells it what
/// the image contains.
fn digit_pattern(ch: char) -> Option<[&'static str; 5]> {
    match ch {
        '0' => Some(["111", "101", "101", "101", "111"]),
        '1' => Some(["010", "110", "010", "010", "111"]),
        '2' => Some(["111", "001", "111", "100", "111"]),
        '3' => Some(["111", "001", "111", "001", "111"]),
        '4' => Some(["101", "101", "111", "001", "001"]),
        '5' => Some(["111", "100", "111", "001", "111"]),
        '6' => Some(["111", "100", "111", "101", "111"]),
        '7' => Some(["111", "001", "010", "010", "010"]),
        '8' => Some(["111", "101", "111", "101", "111"]),
        '9' => Some(["111", "101", "111", "001", "111"]),
        _ => None,
    }
}

fn paint_digit(pixels: &mut [u8], width: usize, x0: usize, y0: usize, ch: char) {
    let pattern = digit_pattern(ch).expect("test digit has a pattern");
    for (row, line) in pattern.iter().enumerate() {
        for (col, bit) in line.chars().enumerate() {
            if bit != '1' {
                continue;
            }
            for dy in 0..SCALE {
                for dx in 0..SCALE {
                    let x = x0 + col * SCALE + dx;
                    let y = y0 + row * SCALE + dy;
                    let at = (y * width + x) * 4;
                    pixels[at..at + 4].copy_from_slice(&[16, 16, 16, 255]);
                }
            }
        }
    }
}

/// 128x96 RGBA frame (scene epoch 3, sequence 7) with "42" painted inside the ROI
/// published to the specialist as pixels (32, 24, 21, 15).
fn synthetic_frame(text: &str) -> StoredFrame {
    let width = 128usize;
    let height = 96usize;
    let mut pixels = Vec::with_capacity(width * height * 4);
    for _ in 0..width * height {
        pixels.extend_from_slice(&[250, 250, 250, 255]);
    }
    for (index, ch) in text.chars().enumerate() {
        paint_digit(
            &mut pixels,
            width,
            FRAME_X + index * (3 * SCALE + CELL_GAP),
            FRAME_Y,
            ch,
        );
    }
    StoredFrame {
        id: 9,
        width: width as u32,
        height: height as u32,
        pixels,
        encoded: false,
        captured_us: NOW,
        sequence: 7,
        scene: 3,
        geometry: Roi::new(0, 0, width as u32, height as u32).unwrap(),
    }
}

/// Decode two digits from the cropped ROI image using only pixel values.
fn decode_digits(frame: &StoredFrame) -> Option<String> {
    if frame.width != ROI_W || frame.height != ROI_H || frame.encoded {
        return None;
    }
    if frame.pixels.len() != (ROI_W * ROI_H * 4) as usize {
        return None;
    }
    let mut text = String::new();
    for index in 0..2usize {
        let x0 = index * (3 * SCALE + CELL_GAP);
        let mut rows = Vec::with_capacity(5);
        for row in 0..5usize {
            let mut line = String::new();
            for col in 0..3usize {
                let x = x0 + col * CELL + CELL / 2;
                let y = row * CELL + CELL / 2;
                let at = (y * ROI_W as usize + x) * 4;
                let luminance = (u16::from(frame.pixels[at])
                    + u16::from(frame.pixels[at + 1])
                    + u16::from(frame.pixels[at + 2]))
                    / 3;
                line.push(if luminance < 128 { '1' } else { '0' });
            }
            rows.push(line);
        }
        let matched = ('0'..='9').find(|candidate| {
            digit_pattern(*candidate)
                .is_some_and(|pattern| pattern.iter().zip(&rows).all(|(want, got)| want == got))
        })?;
        text.push(matched);
    }
    Some(text)
}

fn specialist_body(
    trace: Arc<Mutex<Vec<Value>>>,
    hold: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
) -> Body {
    Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let Some(frame) = ctx.latest_frame() else {
            trace.lock().unwrap().push(json!({"stage": "no_frame"}));
            return Ok(());
        };
        let origin = frame.geometry.desktop(0, 0).unwrap_or((0, 0));
        let text = decode_digits(&frame);
        let meta = json!({
            "program": ctx.program(),
            "function": ctx.function(),
            "event": ctx.event(),
            "source_slot": ctx.source().slot(),
        });
        let payload = text.as_ref().map(|text| json!({
            "kind": "local_ocr",
            "text": text,
            "frame_seq": frame.sequence,
            "scene": frame.scene,
            "captured_us": frame.captured_us,
            "frame": {
                "x": origin.0,
                "y": origin.1,
                "width": frame.width,
                "height": frame.height,
                "bytes": frame.pixels.len(),
            },
            "specialist": meta,
        }));
        trace.lock().unwrap().push(json!({
            "stage": "read",
            "frame_seq": frame.sequence,
            "text": text,
            "bytes": frame.pixels.len(),
            "payload": payload,
        }));
        if let Some((entered, release)) = &hold {
            entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !release.load(Ordering::SeqCst) && !ctx.cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if let Some(payload) = payload {
            let result = ctx.signal(SIGNAL, payload.clone()).map_err(|error| format!("{error:?}"));
            trace.lock().unwrap().push(json!({
                "stage": "signal",
                "payload": payload,
                "delivered": result.as_ref().map(|count| json!(count)).unwrap_or(Value::Null),
                "error": result.as_ref().err().cloned(),
            }));
        } else {
            trace.lock().unwrap().push(json!({"stage": "no_text"}));
        }
        Ok(())
    }))
}

struct Rig {
    host: Host,
    clock: Arc<ManualClock>,
    device: Arc<RecordingDevice>,
    transport: ScriptedTransport,
    trace: Arc<Mutex<Vec<Value>>>,
    frame: Arc<StoredFrame>,
    ocr: Handle,
    judge: Handle,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    durable_dir: Option<PathBuf>,
}

fn build_rig(hold: bool, scripts: Vec<Vec<Step>>, durable: bool) -> Rig {
    let trace: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let hold_gate = hold.then(|| (entered.clone(), release.clone()));
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(60, program_limits()).entry(EntrySpec {
            name: "recognize".to_owned(),
            access: Access::Concurrent(2.try_into().unwrap()),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
            body: specialist_body(trace.clone(), hold_gate),
        }),
    );
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/specialist", 3, 1)));
    let transport = ScriptedTransport::new(scripts);
    let mut config = HostConfig::default();
    config.tools.enabled = true;
    config.concurrency.slots = 16;
    config.security.policy = open_policy();
    let mut durable_dir = None;
    if durable {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("hr-local-specialist-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the durable test directory");
        config.archive.mode = Some(ArchiveMode::Durable);
        config.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
        config.checkpoint.mode = CheckpointMode::Durable;
        config.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
        durable_dir = Some(dir);
    }
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    deps.model = Some(Arc::new(transport.clone()));
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);

    let mut ocr = TriggerConfig::default();
    ocr.source.kind = SourceKind::External;
    ocr.source.external = Some(ExternalSpec { channel: "scan".to_owned() });
    ocr.target.kind = TargetKind::Program;
    ocr.target.program = Some(ProgramRef { id: 60, version: None, function: "recognize".to_owned() });
    ocr.target.policy = QueuePolicy::Ordered;
    ocr.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    ocr.limits.max_fires = Some(8);
    ocr.limits.expires_at_us = Some(u64::MAX / 2);
    ocr.capture.feeds = vec![FeedSpec {
        id: 5,
        roi: Some(ConfigRoi { x: FRAME_X as i32, y: FRAME_Y as i32, w: ROI_W, h: ROI_H }),
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: LATEST_MAX_AGE_MS,
            }),
            ..FeedWindow::default()
        },
        ..FeedSpec::default()
    }];

    let mut judge = TriggerConfig::default();
    judge.source.kind = SourceKind::Signal;
    judge.source.signal = Some(SignalSpec { name: SIGNAL.to_owned() });
    judge.target.kind = TargetKind::Llm;
    judge.inference.protocol = Protocol::Functions;
    judge.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "Decide using the local specialist result only.".to_owned(),
            ..Default::default()
        },
        BlockSpec { kind: BlockKind::Program, source: Some("signal".to_owned()), ..Default::default() },
    ];
    judge.input.tools.tail = vec!["click".to_owned()];
    judge.limits.max_fires = Some(8);
    judge.limits.expires_at_us = Some(u64::MAX / 2);
    judge.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    judge.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;

    let ocr = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(ocr), NOW).expect("OCR Trigger registers");
    let judge = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(judge), NOW).expect("judge Trigger registers");
    let frame = Arc::new(synthetic_frame("42"));
    host.frames().publish(frame.clone());
    let mut rig = Rig { host, clock, device, transport, trace, frame, ocr, judge, entered, release, durable_dir };
    rig.pump_until("scene observed", |host| host.scene().observed);
    rig
}

impl Rig {
    fn pump_until(&mut self, what: &str, mut done: impl FnMut(&Host) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if done(&self.host) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for {what}; events: {:?}; trace: {:?}",
                self.host.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>(),
                self.trace()
            );
            // Keep the known synthetic capture latest at every host step,
            // independent of any capture thread or scene observation that may
            // clear or replace the frame store in between.
            self.host.frames().publish(self.frame.clone());
            let now = self.clock.advance(1_000);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn trace(&self) -> Vec<Value> {
        self.trace.lock().unwrap().clone()
    }

    fn trace_stage(&self, stage: &str) -> Option<Value> {
        self.trace().into_iter().find(|entry| entry["stage"] == stage)
    }

    fn deliver_scan(&mut self) -> usize {
        self.host.frames().publish(self.frame.clone());
        let now = self.clock.now();
        self.host.deliver(Event::ExternalChannel { channel: "scan".to_owned() }, now)
    }

    fn settle(&mut self, what: &str) {
        self.pump_until(what, |host| {
            host.rounds().is_empty()
                && host.llm_rounds().is_empty()
                && !host.programs_busy()
        });
    }
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

#[test]
fn local_specialist_decodes_roi_pixels_and_wakes_a_downstream_model_with_structured_provenance() {
    let script = vec![
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "judge-click".to_owned(),
            name: "click".to_owned(),
            arguments: r#"{"x":64,"y":48}"#.to_owned(),
        }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ];
    let mut rig = build_rig(false, vec![script], true);
    assert_eq!(rig.deliver_scan(), 1, "the scan delivery starts one local specialist round");
    rig.pump_until("specialist result delivered and downstream model settled", |host| {
        host.rounds().is_empty()
            && host.llm_rounds().is_empty()
            && !host.programs_busy()
            && host.device_receipts().any(|receipt| receipt.outcome == DeviceOutcome::Applied)
    });

    let read = rig.trace_stage("read").expect("specialist read the ROI frame");
    assert_eq!(read["text"], json!("42"), "pixel decoder recognized the painted digits: {read:?}");
    assert_eq!(read["bytes"], json!((ROI_W * ROI_H * 4) as usize), "program saw only the authorized ROI bytes");
    let payload = read["payload"].clone();
    assert_eq!(payload["kind"], json!("local_ocr"));
    assert_eq!(payload["text"], json!("42"));
    assert_eq!(payload["frame_seq"], json!(7), "frame sequence travels with the result");
    assert_eq!(payload["scene"], json!(3), "scene epoch travels with the result");
    assert_eq!(payload["captured_us"], json!(NOW), "capture time travels with the result");
    assert_eq!(
        payload["frame"],
        json!({"x": FRAME_X as i32, "y": FRAME_Y as i32, "width": ROI_W, "height": ROI_H, "bytes": (ROI_W * ROI_H * 4) as usize}),
        "the result names the physical ROI geometry"
    );
    assert_eq!(payload["specialist"]["program"], json!(60));
    assert_eq!(payload["specialist"]["function"], json!("recognize"));
    assert_eq!(payload["specialist"]["source_slot"], json!(rig.ocr.slot()));
    assert!(payload["specialist"]["event"].as_u64().is_some_and(|event| event > 0), "host event reference is carried: {payload:?}");
    let signal = rig.trace_stage("signal").expect("specialist emitted its result");
    assert_eq!(signal["delivered"], json!(1), "exactly the downstream judge subscribed to the signal");
    assert_eq!(signal["payload"], payload);

    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1, "local detection costs no model call; only the downstream judge is remote");
    assert_eq!(rig.host.model_counters().0, 1, "one model round for the downstream decision");
    let input = serde_json::to_value(&requests[0].input).expect("serialize request input");
    let input_text = serde_json::to_string(&input).unwrap();
    assert!(!input_text.contains("image_url") && !input_text.contains("data:image"), "the model receives no raw image: {input_text}");
    let mut strings = Vec::new();
    collect_strings(&input, &mut strings);
    let delivered_payload = strings
        .iter()
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(|value| value.get("kind").and_then(Value::as_str) == Some("local_ocr"))
        .expect("the signal payload appears as text in the model request");
    assert_eq!(delivered_payload, payload, "the judge reads the exact structured result plus provenance");
    let payload_bytes = payload.to_string().len();
    let scanned_bytes = (ROI_W * ROI_H * 4) as usize;
    assert!(payload_bytes < scanned_bytes, "structured result ({payload_bytes} B) is smaller than the scanned ROI ({scanned_bytes} B)");

    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1, "only the downstream judge acted");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.expect("click point").x, 64.0);
    assert_eq!(acts[0].at.expect("click point").y, 48.0);
    let receipts: Vec<_> = rig.host.device_receipts().collect();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, DeviceOutcome::Applied);
    assert_eq!(receipts[0].trigger.slot, rig.judge.slot(), "the receipt names the downstream model Trigger");
    let durable_dir = rig.durable_dir.clone();
    drop(rig);
    if let Some(dir) = durable_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn revoking_signal_right_while_the_specialist_waits_withholds_the_late_result() {
    let mut rig = build_rig(true, Vec::new(), false);
    assert_eq!(rig.deliver_scan(), 1);
    let entered = rig.entered.clone();
    rig.pump_until("slow specialist entered its wait", move |_| entered.load(Ordering::SeqCst));
    let read = rig.trace_stage("read").expect("frame was read before revocation");
    assert_eq!(read["text"], json!("42"));
    assert!(
        rig.host.kernel_mut().revoke(None, rig.ocr, Rights::SIGNAL, |_, _, _| true),
        "SIGNAL right is revoked while the program waits"
    );
    assert!(!rig.host.kernel().permits(rig.ocr, Rights::SIGNAL));
    rig.release.store(true, Ordering::SeqCst);
    let trace = rig.trace.clone();
    rig.pump_until("late signal attempt returned", move |_| {
        trace.lock().unwrap().iter().any(|entry| entry["stage"] == "signal")
    });
    rig.settle("specialist round ended with no downstream round");
    let signal = rig.trace_stage("signal").expect("late attempt is recorded");
    assert_eq!(signal["delivered"], json!(0), "revoked SIGNAL right refuses late delivery: {signal:?}");
    assert!(signal["error"].is_null());
    assert!(rig.transport.requests().is_empty(), "no downstream model request started");
    assert!(rig.device.acts().is_empty(), "no action reached the device");
    assert_eq!(rig.host.kernel().state(rig.judge).expect("judge state").fires(), 0, "downstream Trigger never fired");
    assert_eq!(rig.host.model_counters(), (0, 0));
    assert!(rig.host.llm_rounds().is_empty());
}

#[test]
fn cancelling_the_slow_specialist_refuses_its_late_result_and_leaves_no_downstream_work() {
    let mut rig = build_rig(true, Vec::new(), false);
    assert_eq!(rig.deliver_scan(), 1);
    let entered = rig.entered.clone();
    rig.pump_until("slow specialist entered its wait", move |_| entered.load(Ordering::SeqCst));
    rig.host.estop("operator stop");
    rig.release.store(true, Ordering::SeqCst);
    rig.settle("cancelled specialist settled");
    let signal = rig.trace_stage("signal").expect("cancelled program still records its late attempt");
    let refused = signal["delivered"] == json!(0) || !signal["error"].is_null();
    assert!(refused, "late result after cancellation is refused: {signal:?}");
    assert_ne!(signal["delivered"], json!(1));
    let events = rig.host.bus().snapshot(0);
    assert!(
        events.iter().any(|event| event.kind == hyperreactor_kernel::obs::EventKind::ProgramCancelled && event.trigger == Some(rig.ocr)),
        "cancellation is audited for the specialist Trigger"
    );
    assert!(rig.transport.requests().is_empty(), "cancellation started no downstream model request");
    assert!(rig.device.acts().is_empty(), "cancellation reached no device action");
    assert_eq!(rig.host.kernel().state(rig.judge).expect("judge state").fires(), 0);
    assert_eq!(rig.host.model_counters(), (0, 0));
}

#[test]
fn revoking_view_right_makes_the_specialist_report_no_frame_without_a_model_or_device_effect() {
    let mut rig = build_rig(false, Vec::new(), false);
    assert!(rig.host.kernel_mut().revoke(None, rig.ocr, Rights::VIEW, |_, _, _| true));
    assert!(!rig.host.kernel().permits(rig.ocr, Rights::VIEW));
    assert_eq!(rig.deliver_scan(), 1);
    let trace = rig.trace.clone();
    rig.pump_until("specialist recorded a refused frame", move |_| {
        trace.lock().unwrap().iter().any(|entry| entry["stage"] == "no_frame")
    });
    rig.settle("specialist without VIEW settled");
    assert!(rig.trace_stage("read").is_none(), "no frame read happened without VIEW");
    assert!(rig.trace_stage("signal").is_none(), "no result was fabricated or emitted");
    assert!(rig.transport.requests().is_empty(), "no downstream model request started");
    assert!(rig.device.acts().is_empty(), "no device action happened");
    assert_eq!(rig.host.kernel().state(rig.judge).expect("judge state").fires(), 0);
    assert_eq!(rig.host.model_counters(), (0, 0));
}

#[test]
fn a_frame_at_its_exact_age_limit_is_refused_before_the_downstream_trigger_or_device() {
    let mut rig = build_rig(false, Vec::new(), false);
    // docs/HOST.md §5: the latest-frame freshness window is half-open,
    // [captured_us, captured_us + max_age_ms), so the exact limit is refused.
    let limit = rig.frame.captured_us + LATEST_MAX_AGE_MS * 1_000;
    let current = rig.clock.now();
    assert!(
        current < limit,
        "scene observation at {current} must stay inside the frame window ending at {limit}"
    );
    assert_eq!(rig.clock.advance(limit - current), limit);
    assert_eq!(
        rig.deliver_scan(),
        1,
        "the scan delivery starts the specialist round"
    );
    let trace = rig.trace.clone();
    rig.pump_until(
        "specialist recorded a refused frame at its age limit",
        move |_| {
            trace
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry["stage"] == "no_frame")
        },
    );
    rig.settle("specialist with a frame at its age limit settled");
    assert!(
        rig.trace_stage("read").is_none(),
        "no frame was read at the exact age limit"
    );
    assert!(
        rig.trace_stage("signal").is_none(),
        "no result was fabricated or emitted"
    );
    assert!(
        rig.transport.requests().is_empty(),
        "no downstream model request started"
    );
    assert!(rig.device.acts().is_empty(), "no device action happened");
    assert_eq!(
        rig.host
            .kernel()
            .state(rig.judge)
            .expect("judge state")
            .fires(),
        0
    );
    assert_eq!(rig.host.model_counters(), (0, 0));
}
