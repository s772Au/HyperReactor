//! Dynamic capture edits through the real Host management entry (`tg` tool)
//! and the real `ScriptedTransport` ModelRequest path.
//!
//! The contract registry classifies every `capture.*` leaf as `drain`: a round
//! keeps the `Arc<TriggerConfig>` snapshot it was emitted with, and a
//! replacement becomes effective for later rounds. `tg set` below is always
//! issued by a real model round's `tg` function call (host/intents.rs::manage
//! -> Harness::tg), never by direct config mutation.

use hyperreactor_kernel::{
    Handle,
    adapter::{
        self, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage, DeviceRequest, Frame,
        ImageGeometry, Rect, ResponseBody, Scale, Ticket,
    },
    contract::{
        Status, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, Protocol, RenewMode,
            Roi as ConfigRoi, RpmClass, SourceKind, TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::{EventKind, ObsEvent},
    security::{Mode, Policy, Rule},
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

const MS: u64 = 1_000;
const NOW: u64 = 10_000 * MS;
const FAR: u64 = u64::MAX / 4;
const PERIOD_MS: u64 = 1_000;

fn done() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn tg_step(cmd: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: "c0".to_owned(),
        name: "tg".to_owned(),
        arguments: json!({"cmd": cmd}).to_string(),
    })
}

fn hold(ms: u64) -> Step {
    Step::Wait(Duration::from_millis(ms))
}

fn small_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 64, h: 48, dpr: 1.0 };
    info
}

fn clip_pixels(width: u32, height: u32, sequence: u64) -> Vec<u8> {
    let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
    for (i, px) in out.chunks_exact_mut(4).enumerate() {
        let v = ((sequence as u32 + i as u32) % 180 + 40) as u8;
        px[0] = v;
        px[1] = v.wrapping_add(37);
        px[2] = 70;
        px[3] = 255;
    }
    out
}

/// A real recording device whose capture replies report the geometry the host
/// asked for (the same faithful-device shape as capture_feed_blocks.rs).
struct GeometryDevice {
    inner: Arc<RecordingDevice>,
    viewport: (u32, u32),
    dpr: f64,
    pending: Mutex<HashMap<Ticket, (CaptureRequest, u64)>>,
    sequence: AtomicU64,
}

impl GeometryDevice {
    fn new(info: &adapter::SceneInfo) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(RecordingDevice::new(info.clone())),
            viewport: (info.viewport.w, info.viewport.h),
            dpr: info.viewport.dpr,
            pending: Mutex::new(HashMap::new()),
            sequence: AtomicU64::new(0),
        })
    }

    fn captures(&self) -> Vec<CaptureRequest> {
        self.inner
            .requests()
            .iter()
            .filter_map(|(_, request, _)| match request {
                DeviceRequest::Capture(capture) => Some(capture.clone()),
                _ => None,
            })
            .collect()
    }

    /// The host instant carried by every recorded capture request, with its ROI.
    fn capture_times(&self) -> Vec<(Option<Rect>, u64)> {
        self.inner
            .requests()
            .into_iter()
            .filter_map(|(_, request, at_us)| match request {
                DeviceRequest::Capture(capture) => Some((capture.roi, at_us)),
                _ => None,
            })
            .collect()
    }

    fn rewrite(&self, reply: &mut CaptureReply, request: &CaptureRequest, at_us: u64) {
        let css = request.roi.unwrap_or(Rect {
            x: 0,
            y: 0,
            width: self.viewport.0,
            height: self.viewport.1,
        });
        let k = match request.scale {
            Scale::Device => self.dpr,
            Scale::Css => 1.0,
        };
        let half_up = |value: f64| (value + 0.5).floor();
        let origin = (
            half_up(f64::from(css.x) * k) as i32,
            half_up(f64::from(css.y) * k) as i32,
        );
        let size = (
            half_up(f64::from(css.width) * k) as u32,
            half_up(f64::from(css.height) * k) as u32,
        );
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let geometry = ImageGeometry::new(
            css,
            origin.0,
            origin.1,
            request.scale,
            self.dpr,
            size.0,
            size.1,
            self.viewport.0,
            self.viewport.1,
        )
        .ok();
        *reply = CaptureReply {
            frame: Frame {
                w: size.0,
                h: size.1,
                format: "raw".to_owned(),
                bytes: clip_pixels(size.0, size.1, sequence),
            },
            geometry,
            started_us: at_us,
            finished_us: at_us,
        };
    }
}

impl Device for GeometryDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        match request {
            DeviceRequest::Capture(capture) => {
                let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                let ticket = self.inner.send(DeviceRequest::Capture(capture.clone()), now_us);
                pending.insert(ticket, (capture, now_us));
                ticket
            }
            other => self.inner.send(other, now_us),
        }
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = Vec::new();
        for message in self.inner.poll() {
            match message {
                DeviceMessage::Response(mut response) => {
                    if matches!(&response.body, ResponseBody::Capture(_)) {
                        let request = self
                            .pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&response.ticket);
                        if let Some((request, at_us)) = request
                            && let ResponseBody::Capture(reply) = &mut response.body
                        {
                            self.rewrite(reply, &request, at_us);
                        }
                    }
                    out.push(DeviceMessage::Response(response));
                }
                other => out.push(other),
            }
        }
        out
    }

    fn cancel(&self, tickets: &[Ticket]) {
        self.inner.cancel(tickets);
    }

    fn estop(&self, reason: &str) {
        self.inner.estop(reason);
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}

fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

fn manager_config(channel: &str, text: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.identity.ring = hyperreactor_kernel::contract::config::Ring::System;
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..BlockSpec::default()
    }];
    config.input.tools.core = true;
    config.limits.max_fires = Some(1_000);
    config.limits.expires_at_us = Some(FAR);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.context.follow = false;
    config
}

fn capture_trigger(first_ms: u64, period_ms: u64, formats: &[&str]) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "capture-trigger".to_owned(),
        ..BlockSpec::default()
    }];
    config.input.tools.core = true;
    config.capture.feeds = vec![FeedSpec {
        id: 1,
        window: FeedWindow {
            preroll_ms: Some(200),
            fps: Some(10.0),
            ..FeedWindow::default()
        },
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..FeedSpec::default()
    }];
    config.schedule.max_inflight = Some(1);
    config.limits.max_fires = Some(50);
    config.limits.expires_at_us = Some(FAR);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.context.follow = false;
    config
}

fn document(manager: &TriggerConfig, capture: &TriggerConfig, denied: &TriggerConfig) -> String {
    let mut t1 = serde_json::to_value(manager).unwrap();
    t1["slot"] = json!(0);
    t1["rights"] = json!(RIGHTS);
    t1["root_grants"] = json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
        {"holder": "self", "target": "T2", "right": "write:capture"},
    ]);
    let mut t2 = serde_json::to_value(capture).unwrap();
    t2["slot"] = json!(1);
    t2["rights"] = json!(RIGHTS);
    t2["root_grants"] = json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
    ]);
    let mut t3 = serde_json::to_value(denied).unwrap();
    t3["slot"] = json!(2);
    t3["rights"] = json!(RIGHTS);
    t3["root_grants"] = json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
    ]);
    json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"},
        "triggers": [t1, t2, t3],
    })
    .to_string()
}

const RIGHTS: &[&str] = &[
    "fire", "hid", "tts", "hud", "virtual", "commit", "revoke", "renew",
    "condition", "message", "frequency", "capture", "view", "inference",
    "signal", "run", "delegate_frame",
];

struct Rig {
    host: Host,
    device: Arc<GeometryDevice>,
    transport: ScriptedTransport,
    now: u64,
    target: Handle,
}

impl Rig {
    fn new(formats: &[&str], scripts: Vec<Vec<Step>>) -> Self {
        let manager = manager_config("op", "manager-command");
        let target = capture_trigger(11_000, PERIOD_MS, formats);
        let denied = manager_config("unauth", "unauthorized-command");
        let mut host_config = HostConfig::from_json_str(&document(&manager, &target, &denied))
            .expect("the formal HostConfig document parses");
        host_config.security.policy = open_policy();
        host_config.tools.enabled = false;
        host_config.concurrency.slots = 8;
        host_config.device.wake_poll_us = 50;
        host_config.device.idle_poll_us = 200;
        host_config.preroll.retention_us = 60_000_000;
        host_config.clock.start_us = NOW;
        let planned = host_config
            .resolve(NOW)
            .expect("the formal HostConfig resolves")
            .triggers;
        assert_eq!(planned.len(), 3, "manager, capture target and denied manager");
        let info = small_scene();
        let device = GeometryDevice::new(&info);
        let transport = ScriptedTransport::new(scripts);
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone() as Arc<dyn Device>);
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        deps.output = Arc::new(RecordingOutput::new());
        let mut host = Host::new(host_config, deps);
        for _ in 0..2_000 {
            if host.scene().observed {
                break;
            }
            host.step(NOW);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        let mut handles = Vec::new();
        for trigger in &planned {
            let handle = host
                .register_planned(trigger, NOW)
                .unwrap_or_else(|e| panic!("register {}: {e}", trigger.id));
            handles.push(handle);
        }
        for trigger in &planned {
            for grant in &trigger.grants {
                let holder = host.harness().resolve(&grant.holder).expect("holder resolves");
                let target = host.harness().resolve(&grant.target).expect("target resolves");
                host.allow_root(holder, target, &grant.op)
                    .unwrap_or_else(|e| panic!("allow_root {}", e));
            }
        }
        let manager = host.harness().resolve("T1").expect("T1 is the manager");
        let target = host.harness().resolve("T2").expect("T2 is the capture target");
        let denied = host.harness().resolve("T3").expect("T3 is the denied manager");
        assert_eq!(handles, vec![manager, target, denied], "configured slots map to T1/T2/T3");
        let mut rig = Self {
            host,
            device,
            transport,
            now: NOW,
            target,
        };
        rig.host.step(rig.now);
        rig
    }

    fn step(&mut self) {
        self.now += MS;
        self.host.step(self.now);
        thread::sleep(Duration::from_micros(200));
    }

    fn pump(&mut self) {
        self.host.step(self.now);
        thread::sleep(Duration::from_millis(1));
    }

    fn advance_to(&mut self, until_us: u64) {
        while self.now < until_us {
            self.step();
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.transport.requests()
    }

    fn requests_for(&self, marker: &str) -> Vec<ModelRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request_text(request).contains(marker))
            .collect()
    }

    fn settle(&mut self, expected_requests: usize) {
        for _ in 0..4_000 {
            if self.requests().len() >= expected_requests
                && self.host.rounds().is_empty()
                && self.host.llm_rounds().is_empty()
            {
                return;
            }
            self.pump();
        }
        panic!(
            "host did not settle: requests={}, rounds={}, llm_rounds={}",
            self.requests().len(),
            self.host.rounds().len(),
            self.host.llm_rounds().len()
        );
    }

    /// Settle the capture trigger after its due instant while advancing the
    /// manual clock a little so scripted transport events are collected.
    fn settle_target_round(&mut self, expected_target_requests: usize, marker: &str) {
        for _ in 0..4_000 {
            if self.requests_for(marker).len() >= expected_target_requests
                && self.host.rounds().is_empty()
                && self.host.llm_rounds().is_empty()
            {
                return;
            }
            self.step();
        }
        panic!(
            "capture target round did not settle: requests={}, target={}, rounds={}, llm_rounds={}",
            self.requests().len(),
            self.requests_for(marker).len(),
            self.host.rounds().len(),
            self.host.llm_rounds().len()
        );
    }

    fn deliver(&mut self, channel: &str) {
        let n = self.host.deliver(
            Event::ExternalChannel { channel: channel.to_owned() },
            self.now,
        );
        assert_eq!(n, 1, "one turn on {channel}");
        self.now += MS;
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn target_assembled(&self) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| {
                event.kind == EventKind::RoundAssembled && event.trigger == Some(self.target)
            })
            .collect()
    }

    fn refusals(&self) -> Vec<ObsEvent> {
        self.events(EventKind::Other("intent.refused".to_owned()))
    }

    fn target_config(&self) -> Value {
        serde_json::to_value(self.host.kernel().config(self.target).expect("live target").as_ref()).unwrap()
    }

    fn target_version(&self) -> u64 {
        self.host
            .kernel()
            .state(self.target)
            .expect("live target state")
            .version()
            .get()
    }

    fn config_changed_versions(&self) -> Vec<u64> {
        self.events(EventKind::TriggerConfigChanged)
            .iter()
            .filter(|event| event.trigger == Some(self.target))
            .filter_map(|event| event.data["version"].as_u64())
            .collect()
    }
}

fn user_content(request: &ModelRequest) -> Vec<Value> {
    request
        .input
        .iter()
        .rev()
        .find(|item| item["role"] == "user" && item["content"].is_array())
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default()
}

fn request_text(request: &ModelRequest) -> String {
    user_content(request)
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn image_urls(request: &ModelRequest) -> Vec<String> {
    user_content(request)
        .iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'\n' | b'\r' | b' ' => continue,
            other => panic!("unexpected base64 byte {other}"),
        } as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}

fn jpeg_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG SOI");
    let mut i = 2usize;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        let length = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        let sof = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if sof {
            let height = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
            return (width, height);
        }
        i += 2 + length;
    }
    panic!("no JPEG SOF marker in {} bytes", bytes.len());
}

fn image_geometry(url: &str) -> (u32, u32) {
    let payload = url
        .strip_prefix("data:image/jpeg;base64,")
        .unwrap_or_else(|| panic!("unexpected image URL prefix: {}", &url[..url.len().min(40)]));
    jpeg_size(&base64_decode(payload))
}

fn assert_images(request: &ModelRequest, expected: &[(u32, u32)], label: &str) -> Vec<String> {
    let urls = image_urls(request);
    let sizes: Vec<_> = urls.iter().map(|url| image_geometry(url)).collect();
    assert_eq!(urls.len(), expected.len(), "{label}: image count: {sizes:?}");
    assert_eq!(sizes, expected, "{label}: image geometry");
    urls
}

fn degraded(reason: &str, assembled: &ObsEvent) -> bool {
    assembled.data["degraded"]
        .as_array()
        .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(reason)))
}

/// Assert the capture-window/fps evidence carried by the round.assembled event.
/// The ModelRequest payload does not carry fps or a frame count; the media
/// report is produced from the same prepared block the request assembled and
/// its frame_offsets_us are the real device-reported capture timestamps.
fn assert_window_event(
    event: &ObsEvent,
    window: &str,
    planned: usize,
    min_gap_us: u64,
    max_gap_us: u64,
    span_us: u64,
) {
    let media = &event.data["media"][0];
    assert_eq!(media["window"], json!(window), "media window: {media}");
    assert_eq!(media["planned"], json!(planned), "media planned: {media}");
    assert_eq!(media["filled"], json!(planned), "media filled: {media}");
    assert_eq!(media["missing"], json!(0), "media missing: {media}");
    let offsets: Vec<i64> = media["frame_offsets_us"]
        .as_array()
        .expect("frame_offsets_us array")
        .iter()
        .map(|value| value.as_i64().expect("signed offset"))
        .collect();
    assert_eq!(offsets.len(), planned, "one offset per planned instant: {media}");
    for pair in offsets.windows(2) {
        let gap = (pair[1] - pair[0]).unsigned_abs();
        assert!(
            (min_gap_us..=max_gap_us).contains(&gap),
            "consecutive frame gap {gap}us outside {min_gap_us}..={max_gap_us}us: {media}"
        );
    }
    let first = *offsets.first().expect("offsets");
    let last = *offsets.last().expect("offsets");
    let span = (last - first).unsigned_abs();
    assert!(
        span.abs_diff(span_us) <= 40_000,
        "frame span {span}us should be about {span_us}us: {media}"
    );
}

// ---------------------------------------------------------------------------
// 1. A combined capture edit changes the next real ModelRequest and drops the
//    old version's ready blocks.
// ---------------------------------------------------------------------------
#[test]
fn combined_capture_edit_changes_the_next_request_and_invalidates_ready_blocks() {
    // Resource changes (ROI, formats, budget) combined with a real window/fps
    // change: preroll 200ms@10fps (3 instants) -> 300ms@20fps (7 instants).
    let combo = r#"set T2 {"capture":{"feeds":[{"roi":{"x":8,"y":4,"w":32,"h":24},"formats":["raw","flow"],"window":{"latest":null,"preroll_ms":300,"fps":20.0}}],"budget":{"max_images":2}}}"#;
    // A second edit changes only fps, keeping the 300ms window: 20 -> 10 fps.
    let fps_only = r#"set T2 {"capture":{"feeds":[{"window":{"preroll_ms":300,"fps":10.0}}]}}"#;
    let mut rig = Rig::new(
        &["raw"],
        vec![
            vec![done()],
            vec![tg_step(combo), done()],
            vec![done()],
            vec![tg_step(fps_only), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    let first = &rig.requests_for("capture-trigger")[0];
    let old_urls = assert_images(first, &[(64, 48)], "before the edit");
    assert_eq!(rig.target_version(), 1, "the initial configuration is version 1");
    // The round.assembled media report of round 1: 200ms at 10fps = 3 instants
    // about 100ms apart.
    let assembled = rig.target_assembled();
    assert_eq!(assembled.len(), 1, "one RoundAssembled event after the first round");
    assert_window_event(&assembled[0], "preroll_ms", 3, 50_000, 150_000, 200_000);
    let ready_before = rig.host.preroll().ready_stats();
    assert!(ready_before.blocks >= 1, "the old version prepared a ready block: {ready_before:?}");
    assert!(
        rig.device.captures().iter().any(|request| {
            request.roi.is_none_or(|roi| {
                roi.x == 0 && roi.y == 0 && roi.width == 64 && roi.height == 48
            })
        }),
        "the old feed captured the full viewport"
    );

    // A real model round issues the tg tool call through the Host management
    // entry; the manager's own request is the second ScriptedTransport request.
    rig.deliver("op");
    rig.settle(2);
    assert!(
        rig.refusals().is_empty(),
        "the accepted edit is not refused: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 2, "the capture edit installed version 2");
    assert!(
        rig.config_changed_versions().contains(&2),
        "TriggerConfigChanged reports version 2: {:?}",
        rig.config_changed_versions()
    );
    let feeds = &rig.target_config()["capture"]["feeds"];
    assert_eq!(feeds[0]["formats"], json!(["raw", "flow"]));
    assert_eq!(feeds[0]["roi"], json!({"x": 8, "y": 4, "w": 32, "h": 24}));
    assert_eq!(feeds[0]["window"]["preroll_ms"], json!(300));
    assert_eq!(feeds[0]["window"]["fps"], json!(20.0));
    assert_eq!(rig.target_config()["capture"]["budget"]["max_images"], json!(2));
    let ready_after_edit = rig.host.preroll().ready_stats();
    assert!(
        ready_after_edit.invalidated > ready_before.invalidated,
        "the old version's ready blocks were invalidated: before={ready_before:?} after={ready_after_edit:?}"
    );

    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    let second = &rig.requests_for("capture-trigger")[1];
    let new_urls = assert_images(second, &[(32, 24), (32, 24)], "after the edit");
    assert!(
        new_urls.iter().all(|url| !old_urls.contains(url)),
        "the new request carries no old version image URL"
    );
    // The ModelRequest payload has no fps/frame-count field; the assembled
    // media event and the real device capture requests show the window/fps:
    // 300ms at 20fps = 7 instants about 50ms apart, spanning about 300ms.
    let assembled = rig.target_assembled();
    assert_eq!(assembled.len(), 2, "one RoundAssembled event per target round");
    assert_window_event(&assembled[1], "preroll_ms", 7, 25_000, 90_000, 300_000);
    let ready_final = rig.host.preroll().ready_stats();
    assert!(
        ready_final.blocks >= 2,
        "the store keeps at least two ready blocks (aggregate stats only): {ready_final:?}"
    );
    let clipped: Vec<_> = rig
        .device
        .captures()
        .into_iter()
        .filter(|request| {
            request.roi.is_some_and(|roi| {
                roi.x == 8 && roi.y == 4 && roi.width == 32 && roi.height == 24
            })
        })
        .collect();
    assert!(!clipped.is_empty(), "the new ROI reached the real device capture requests");
    let clipped_sends: Vec<u64> = rig
        .device
        .capture_times()
        .into_iter()
        .filter_map(|(roi, at)| match roi {
            Some(roi) if roi.x == 8 && roi.y == 4 && roi.width == 32 && roi.height == 24 => {
                Some(at)
            }
            _ => None,
        })
        .collect();
    assert!(
        clipped_sends.len() >= 7,
        "the real device was asked for >= 7 clipped captures: {clipped_sends:?}"
    );
    let send_span = clipped_sends
        .iter()
        .max()
        .unwrap()
        .saturating_sub(*clipped_sends.iter().min().unwrap());
    assert!(
        (280_000..=320_000).contains(&send_span),
        "the clipped device captures span about 300ms (at {send_span}us): {clipped_sends:?}"
    );
    let ok: Vec<_> = assembled
        .iter()
        .filter(|event| event.data["degraded"].as_array().is_some_and(|v| v.is_empty()))
        .collect();
    assert_eq!(ok.len(), 2, "the two-image budget is met without degradation");

    // A second, fps-only edit (20 -> 10, same 300ms window) reaches the next
    // round too: 4 instants about 100ms apart instead of 7 at 50ms.
    rig.deliver("op");
    rig.settle(4);
    assert!(
        rig.refusals().is_empty(),
        "the fps-only edit is accepted: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 3, "the fps-only edit installed version 3");
    assert!(
        rig.config_changed_versions().contains(&3),
        "TriggerConfigChanged reports version 3: {:?}",
        rig.config_changed_versions()
    );
    let feeds = &rig.target_config()["capture"]["feeds"];
    assert_eq!(feeds[0]["window"]["preroll_ms"], json!(300));
    assert_eq!(feeds[0]["window"]["fps"], json!(10.0));
    rig.advance_to(13_000 * MS);
    rig.settle_target_round(3, "capture-trigger");
    let third = &rig.requests_for("capture-trigger")[2];
    assert_images(third, &[(32, 24), (32, 24)], "after the fps-only edit");
    let assembled = rig.target_assembled();
    assert_eq!(assembled.len(), 3, "one RoundAssembled event per target round");
    assert_window_event(&assembled[2], "preroll_ms", 4, 50_000, 160_000, 300_000);
    assert!(
        assembled
            .iter()
            .all(|event| event.data["degraded"].as_array().is_some_and(|v| v.is_empty())),
        "all three rounds met the two-image budget without degradation"
    );
    assert!(
        rig.events(EventKind::FrameDropped).is_empty(),
        "no frame was dropped while preparing the new windows"
    );
}

// ---------------------------------------------------------------------------
// 2. An in-flight round keeps its snapshot while the capture edit waits for
//    the drain; the following round uses the new configuration.
// ---------------------------------------------------------------------------
#[test]
fn in_flight_round_keeps_the_old_snapshot_and_the_next_round_uses_the_edit() {
    let script = r#"set T2 {"capture":{"feeds":[{"roi":{"x":4,"y":2,"w":48,"h":32},"formats":["raw"],"window":{"latest":null,"preroll_ms":100,"fps":10.0}}]}}"#;
    let mut rig = Rig::new(
        &["raw"],
        vec![
            // A 3s real-time hold leaves a wide margin for the manager tg call;
            // the test waits for completion with bounded pumps, not a fixed sleep.
            vec![hold(3_000), done()],
            vec![tg_step(script), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    // The first target round is started and its request is held open by the
    // ScriptedTransport wait; it is genuinely in flight while the edit runs.
    for _ in 0..4_000 {
        if !rig.requests_for("capture-trigger").is_empty() {
            break;
        }
        rig.step();
    }
    assert_eq!(rig.requests_for("capture-trigger").len(), 1, "the old round is in flight");
    let old_request = rig.requests_for("capture-trigger")[0].clone();
    let old_images = image_urls(&old_request);
    assert_eq!(image_geometry(&old_images[0]), (64, 48), "the in-flight request used the old full-viewport ROI");
    assert!(!rig.host.llm_rounds().is_empty(), "the target round still holds its stream");
    let ready_before_edit = rig.host.preroll().ready_stats();
    assert!(ready_before_edit.blocks >= 1, "the old version holds ready blocks: {ready_before_edit:?}");

    rig.deliver("op");
    // Let the manager round finish its tg tool call without waiting for the
    // held target round to drain.
    for _ in 0..2_000 {
        if rig.requests().len() >= 2
            && rig.host.kernel().state(rig.target).unwrap().status() == Status::Draining
        {
            break;
        }
        rig.pump();
    }
    assert!(
        rig.refusals().is_empty(),
        "the parked edit is accepted: {:?}",
        rig.refusals()
    );
    assert!(
        !rig.host.llm_rounds().is_empty(),
        "the old target round is still in flight while the edit is parked"
    );
    assert_eq!(
        rig.host.kernel().state(rig.target).unwrap().status(),
        Status::Draining,
        "a drain edit with an active round parks the target"
    );
    assert_eq!(rig.target_version(), 1, "the effective configuration is still version 1");
    let effective = rig.host.kernel().config(rig.target).unwrap();
    assert!(effective.capture.feeds[0].roi.is_none(), "the old ROI remains effective");
    assert_eq!(effective.capture.feeds[0].formats, vec!["raw".to_owned()]);
    assert_eq!(rig.requests_for("capture-trigger").len(), 1, "no new target round started while draining");
    let old_round = rig
        .host
        .llm_rounds()
        .iter()
        .find(|round| round.source == rig.target)
        .expect("the old target round is still held");
    assert_eq!(old_round.version, 1, "the in-flight ModelRound keeps version 1");
    let snapshot = old_round.config.as_ref().expect("the round carries its config snapshot");
    assert!(snapshot.capture.feeds[0].roi.is_none(), "the in-flight snapshot keeps the old ROI");
    assert_eq!(snapshot.capture.feeds[0].formats, vec!["raw".to_owned()]);
    assert_eq!(snapshot.capture.feeds[0].window.preroll_ms, Some(200));
    rig.pump();
    assert!(
        rig.host.preroll().ready_stats().blocks == 0,
        "the parked edit invalidated the old version's ready blocks; none are kept for the transitioning version: {:?}",
        rig.host.preroll().ready_stats()
    );

    // The old round finishes its scripted stream normally (Completed, not
    // Cancelled/aborted) under the old snapshot, then the drain activates
    // version 2. The wait is bounded and driven by host steps.
    for _ in 0..8_000 {
        if rig.host.llm_rounds().is_empty()
            && rig.host.kernel().state(rig.target).unwrap().status() == Status::Running
        {
            break;
        }
        rig.pump();
    }
    assert!(rig.host.llm_rounds().is_empty(), "the old round completed its scripted stream");
    let committed = rig
        .events(EventKind::RoundCommitted)
        .iter()
        .filter(|event| event.trigger == Some(rig.target))
        .count();
    let aborted = rig
        .events(EventKind::RoundAborted)
        .iter()
        .filter(|event| event.trigger == Some(rig.target))
        .count();
    assert!(committed >= 1, "the old round completed normally (round.committed), not cancelled: committed={committed} aborted={aborted}");
    assert_eq!(aborted, 0, "the drain edit did not abort the old round");
    assert_eq!(rig.target_version(), 2, "the edit takes effect after the in-flight round drains");
    assert_eq!(rig.host.kernel().state(rig.target).unwrap().status(), Status::Running);

    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    let new_request = &rig.requests_for("capture-trigger")[1];
    let new_urls = assert_images(new_request, &[(48, 32)], "after the drain");
    assert!(new_urls.iter().all(|url| !old_images.contains(url)));
    let feed = &rig.host.kernel().config(rig.target).unwrap().capture.feeds[0];
    assert_eq!(feed.roi, Some(ConfigRoi { x: 4, y: 2, w: 48, h: 32 }));
    assert!(
        rig.device.captures().iter().any(|request| request.roi.is_some_and(|roi| {
            roi.x == 4 && roi.y == 2 && roi.width == 48 && roi.height == 32
        })),
        "the new ROI reached the device after the drain"
    );
}

// ---------------------------------------------------------------------------
// 3. Illegal ROI, reserved feed id, missing write grant and a stale version
//    are all refused atomically: config, version and the next request do not
//    change.
// ---------------------------------------------------------------------------
#[test]
fn illegal_reserved_unauthorized_and_stale_edits_are_refused_atomically() {
    let invalid_roi = r#"set T2 {"capture":{"feeds":[{"roi":{"x":0,"y":0,"w":0,"h":24}}]}}"#;
    let reserved_id = r#"set T2 {"capture":{"feeds":[{"id":4294967294}]}}"#;
    let unauthorized = r#"set T2 {"capture":{"feeds":[{"roi":{"x":1,"y":1,"w":10,"h":10}}]}}"#;
    let valid_roi = r#"set T2 {"capture":{"feeds":[{"roi":{"x":8,"y":4,"w":32,"h":24}}]}}"#;
    let stale_version = r#"set T2 {"v":1,"capture":{"feeds":[{"roi":{"x":16,"y":12,"w":16,"h":12}}]}}"#;
    let mut rig = Rig::new(
        &["raw"],
        vec![
            vec![done()],
            vec![tg_step(invalid_roi), done()],
            vec![tg_step(reserved_id), done()],
            vec![tg_step(unauthorized), done()],
            vec![tg_step(valid_roi), done()],
            vec![tg_step(stale_version), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[0], &[(64, 48)], "initial");
    let original = rig.target_config();
    assert_eq!(rig.target_version(), 1);

    // 1. Illegal ROI (w=0) is refused by validation.
    rig.deliver("op");
    rig.settle(2);
    assert_eq!(rig.refusals().len(), 1, "illegal ROI refused: {:?}", rig.refusals());
    assert_eq!(rig.target_config(), original, "illegal ROI leaves the configuration untouched");
    assert_eq!(rig.target_version(), 1);

    // 2. The reserved feed id is refused.
    rig.deliver("op");
    rig.settle(3);
    assert_eq!(rig.refusals().len(), 2, "reserved feed id refused: {:?}", rig.refusals().last());
    assert_eq!(rig.target_config(), original, "reserved feed id leaves the configuration untouched");
    assert_eq!(rig.target_version(), 1);

    // 3. T3 has no write:capture grant on T2; the well-formed ROI edit is denied.
    rig.deliver("unauth");
    rig.settle(4);
    assert_eq!(rig.refusals().len(), 3, "unauthorized edit refused: {:?}", rig.refusals().last());
    assert_eq!(rig.requests().len(), 4, "the denied manager still had its own model round");
    assert_eq!(rig.target_config(), original, "an unauthorized edit changes no configuration");
    assert_eq!(rig.target_version(), 1);

    // 4. A valid grant succeeds once; the accepted ROI becomes version 2.
    rig.deliver("op");
    rig.settle(5);
    assert_eq!(rig.refusals().len(), 3, "the authorized ROI edit is accepted");
    assert_eq!(rig.target_version(), 2);
    assert_eq!(
        rig.host.kernel().config(rig.target).unwrap().capture.feeds[0].roi,
        Some(ConfigRoi { x: 8, y: 4, w: 32, h: 24 })
    );
    let accepted = rig.target_config();

    // 5. A stale `v:1` against the now-current version 2 is refused.
    rig.deliver("op");
    rig.settle(6);
    assert_eq!(rig.refusals().len(), 4, "stale version refused: {:?}", rig.refusals().last());
    assert_eq!(rig.target_config(), accepted, "the stale version leaves version 2 untouched");
    assert_eq!(rig.target_version(), 2);

    // The next round reflects only the accepted ROI edit; the refused patches
    // (w=0, reserved id, unauthorized ROI, stale-version ROI) never landed.
    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    let urls = assert_images(&rig.requests_for("capture-trigger")[1], &[(32, 24)], "accepted edit only");
    assert_eq!(urls.len(), 1, "still one raw image, not an unauthorized/reserved/stale result");
    assert!(rig.host.kernel().config(rig.target).unwrap().capture.feeds[0].formats == vec!["raw".to_owned()]);
}

// ---------------------------------------------------------------------------
// 4. Tightening the capture budget: max_images drops the oldest unpinned
//    image, max_bytes drops the rest, and max_images=0 is refused by the
//    lower-bound validation without changing the next request.
// ---------------------------------------------------------------------------
#[test]
fn budget_tightening_truncates_and_the_zero_lower_bound_is_refused() {
    let max_images_one = r#"set T2 {"capture":{"budget":{"max_images":1}}}"#;
    let max_bytes_one = r#"set T2 {"capture":{"budget":{"max_bytes":1}}}"#;
    let max_images_zero = r#"set T2 {"capture":{"budget":{"max_images":0}}}"#;
    let mut rig = Rig::new(
        &["raw", "flow"],
        vec![
            vec![done()],
            vec![tg_step(max_images_one), done()],
            vec![done()],
            vec![tg_step(max_bytes_one), done()],
            vec![done()],
            vec![tg_step(max_images_zero), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[0], &[(64, 48), (64, 48)], "unlimited");
    assert_eq!(rig.target_version(), 1);

    // Tighten max_images from unbounded to 1.
    rig.deliver("op");
    rig.settle(2);
    assert!(rig.refusals().is_empty(), "max_images=1 is accepted: {:?}", rig.refusals());
    assert_eq!(rig.target_version(), 2);
    assert_eq!(rig.target_config()["capture"]["budget"]["max_images"], json!(1));
    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[1], &[(64, 48)], "max_images=1");
    let assembled = rig.target_assembled();
    assert!(
        degraded("the capture budget dropped 1 oldest unpinned image(s)", assembled.last().unwrap()),
        "the drop is reported on round.assembled: {:?}",
        assembled.last().unwrap().data["degraded"]
    );

    // Tighten max_bytes to 1: the remaining image also goes; the request keeps
    // its text observation and reports the drop.
    rig.deliver("op");
    rig.settle(3);
    assert!(rig.refusals().is_empty(), "max_bytes=1 is accepted: {:?}", rig.refusals());
    assert_eq!(rig.target_version(), 3);
    assert_eq!(rig.target_config()["capture"]["budget"]["max_bytes"], json!(1));
    rig.advance_to(13_000 * MS);
    rig.settle_target_round(3, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[2], &[], "max_bytes=1");
    let assembled = rig.target_assembled();
    assert!(
        degraded("the capture budget dropped 2 oldest unpinned image(s)", assembled.last().unwrap()),
        "both images are reported dropped after max_bytes tightening: {:?}",
        assembled.last().unwrap().data["degraded"]
    );
    let before_refused = rig.target_config();

    // max_images=0 violates the documented >= 1 lower bound. The whole edit
    // is rejected; version, budget and the following request stay unchanged.
    rig.deliver("op");
    rig.settle(4);
    assert_eq!(rig.refusals().len(), 1, "max_images=0 is refused: {:?}", rig.refusals().last());
    assert_eq!(rig.target_config(), before_refused, "the zero budget edits nothing");
    assert_eq!(rig.target_version(), 3, "the rejected edit increments no version");
    rig.advance_to(14_000 * MS);
    rig.settle_target_round(4, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[3], &[], "after zero-budget refusal");
    let assembled = rig.target_assembled();
    assert!(
        degraded("the capture budget dropped 2 oldest unpinned image(s)", assembled.last().unwrap()),
        "the refused zero budget does not change the effective drop: {:?}",
        assembled.last().unwrap().data["degraded"]
    );
    assert_eq!(rig.target_config()["capture"]["budget"]["max_images"], json!(1));
}

// ---------------------------------------------------------------------------
// 5. Switching the capture window mode through `tg set`: latest and range
//    windows reach the next round, and invalid window edits are refused
//    atomically without changing the effective version or configuration.
// ---------------------------------------------------------------------------
#[test]
fn window_mode_edits_reach_the_next_round_and_invalid_windows_are_refused() {
    let refused_conflict =
        r#"set T2 {"capture":{"feeds":[{"window":{"latest":{"count":0,"max_age_ms":0}}}]}}"#;
    let to_latest = r#"set T2 {"capture":{"feeds":[{"window":{"latest":{"count":2,"max_age_ms":500},"preroll_ms":null,"fps":null}}]}}"#;
    let refused_missing_fps =
        r#"set T2 {"capture":{"feeds":[{"window":{"range_ms":[-400,-100]}}]}}"#;
    let to_range = r#"set T2 {"capture":{"feeds":[{"window":{"latest":null,"range_ms":[-400,-100],"fps":10.0}}]}}"#;
    let refused_bad_range = r#"set T2 {"capture":{"feeds":[{"window":{"range_ms":[0,-100]}}]}}"#;
    let mut rig = Rig::new(
        &["raw"],
        vec![
            vec![done()],
            vec![tg_step(refused_conflict), done()],
            vec![tg_step(to_latest), done()],
            vec![done()],
            vec![tg_step(refused_missing_fps), done()],
            vec![tg_step(to_range), done()],
            vec![done()],
            vec![tg_step(refused_bad_range), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[0],
        &[(64, 48)],
        "initial preroll window",
    );
    let assembled = rig.target_assembled();
    assert_eq!(
        assembled.len(),
        1,
        "one RoundAssembled event after the first round"
    );
    assert_window_event(&assembled[0], "preroll_ms", 3, 50_000, 150_000, 200_000);
    let initial = rig.target_config();
    assert_eq!(rig.target_version(), 1);

    // A patch that adds latest while preroll_ms/fps are still set breaks the
    // single-window rule and the count/max_age lower bounds; the whole edit is
    // refused and the effective configuration stays at version 1.
    rig.deliver("op");
    rig.settle(2);
    assert_eq!(
        rig.refusals().len(),
        1,
        "conflicting latest window refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        initial,
        "the refused window edit changes nothing"
    );
    assert_eq!(rig.target_version(), 1);

    // Clear the preroll mode and its fps in the same patch: latest with two
    // fresh frames becomes version 2.
    rig.deliver("op");
    rig.settle(3);
    assert_eq!(
        rig.refusals().len(),
        1,
        "the latest window edit is accepted: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_version(),
        2,
        "the latest window edit installed version 2"
    );
    assert!(
        rig.config_changed_versions().contains(&2),
        "TriggerConfigChanged reports version 2: {:?}",
        rig.config_changed_versions()
    );
    let feeds = &rig.target_config()["capture"]["feeds"];
    assert_eq!(
        feeds[0]["window"]["latest"],
        json!({"count": 2, "max_age_ms": 500})
    );
    assert!(
        feeds[0]["window"]["preroll_ms"].is_null(),
        "preroll_ms was cleared"
    );
    assert!(
        feeds[0]["window"]["fps"].is_null(),
        "fps was cleared for the latest window"
    );

    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[1],
        &[(64, 48)],
        "latest window",
    );
    let assembled = rig.target_assembled();
    assert_eq!(
        assembled.len(),
        2,
        "one RoundAssembled event per target round"
    );
    let media = &assembled[1].data["media"][0];
    assert_eq!(media["window"], json!("latest"), "media window: {media}");
    assert_eq!(media["planned"], json!(2), "media planned: {media}");
    assert_eq!(media["filled"], json!(2), "media filled: {media}");
    assert_eq!(media["unique"], json!(2), "media unique: {media}");
    assert_eq!(media["missing"], json!(0), "media missing: {media}");
    assert_eq!(media["complete"], json!(true), "media complete: {media}");
    assert_eq!(media["truncated"], json!(false), "media truncated: {media}");
    let offsets: Vec<i64> = media["frame_offsets_us"]
        .as_array()
        .expect("frame_offsets_us array")
        .iter()
        .map(|value| value.as_i64().expect("signed offset"))
        .collect();
    assert_eq!(offsets.len(), 2, "two latest frame offsets: {media}");
    assert!(
        offsets.windows(2).all(|pair| pair[0] <= pair[1]),
        "latest frames are ordered oldest to newest: {media}"
    );
    assert!(
        offsets.iter().all(|offset| (-500_000..=0).contains(offset)),
        "latest frames are fresh within max_age_ms and not after the anchor: {media}"
    );

    // A range_ms patch that leaves latest set and omits fps is refused for the
    // same mode/fps rules; version 2 stays effective.
    let before_range = rig.target_config();
    rig.deliver("op");
    rig.settle(5);
    assert_eq!(
        rig.refusals().len(),
        2,
        "range without clearing latest refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        before_range,
        "the refused range edit changes nothing"
    );
    assert_eq!(rig.target_version(), 2);

    // Clearing latest and giving range_ms with fps becomes version 3.
    rig.deliver("op");
    rig.settle(6);
    assert_eq!(
        rig.refusals().len(),
        2,
        "the range window edit is accepted: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_version(),
        3,
        "the range window edit installed version 3"
    );
    assert!(
        rig.config_changed_versions().contains(&3),
        "TriggerConfigChanged reports version 3: {:?}",
        rig.config_changed_versions()
    );
    let feeds = &rig.target_config()["capture"]["feeds"];
    assert_eq!(feeds[0]["window"]["range_ms"], json!([-400, -100]));
    assert_eq!(feeds[0]["window"]["fps"], json!(10.0));
    assert!(
        feeds[0]["window"]["latest"].is_null(),
        "latest was cleared for the range window"
    );

    rig.advance_to(13_000 * MS);
    rig.settle_target_round(3, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[2],
        &[(64, 48)],
        "range window",
    );
    let assembled = rig.target_assembled();
    assert_eq!(
        assembled.len(),
        3,
        "one RoundAssembled event per target round"
    );
    assert_window_event(&assembled[2], "range_ms", 4, 50_000, 160_000, 300_000);

    // A range whose start is not before its end is refused; the effective
    // window stays the same and the next round keeps the range evidence.
    let before_bad_range = rig.target_config();
    rig.deliver("op");
    rig.settle(8);
    assert_eq!(
        rig.refusals().len(),
        3,
        "an unordered range is refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        before_bad_range,
        "the refused range order changes nothing"
    );
    assert_eq!(rig.target_version(), 3);
    rig.advance_to(14_000 * MS);
    rig.settle_target_round(4, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[3],
        &[(64, 48)],
        "after the refused range edit",
    );
    let assembled = rig.target_assembled();
    assert_eq!(
        assembled.len(),
        4,
        "one RoundAssembled event per target round"
    );
    assert_window_event(&assembled[3], "range_ms", 4, 50_000, 160_000, 300_000);
    assert_eq!(
        rig.refusals().len(),
        3,
        "no unexpected refusal was recorded"
    );
}

// ---------------------------------------------------------------------------
// 6. Feed-level detail/quality/max_frames/max_bytes edits: detail and JPEG
//    quality shape the next request, max_frames truncates to the newest frame
//    and skips flow, max_bytes=1 leaves the feed missing; invalid zero bounds
//    and out-of-range quality are refused atomically.
// ---------------------------------------------------------------------------
#[test]
fn feed_detail_quality_and_caps_edits_shape_the_next_round() {
    let quality_detail = r#"set T2 {"capture":{"feeds":[{"quality":30,"detail":"low"}]}}"#;
    let max_frames_one = r#"set T2 {"capture":{"feeds":[{"max_frames":1}]}}"#;
    let max_bytes_one = r#"set T2 {"capture":{"feeds":[{"max_bytes":1}]}}"#;
    let zero_feeds =
        r#"set T2 {"capture":{"feeds":[{"quality":19,"max_frames":0,"max_bytes":0}]}}"#;
    let quality_high = r#"set T2 {"capture":{"feeds":[{"quality":101}]}}"#;
    let mut rig = Rig::new(
        &["raw", "flow"],
        vec![
            vec![done()],
            vec![tg_step(quality_detail), done()],
            vec![done()],
            vec![tg_step(max_frames_one), done()],
            vec![done()],
            vec![tg_step(max_bytes_one), done()],
            vec![done()],
            vec![tg_step(zero_feeds), done()],
            vec![tg_step(quality_high), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    let first = &rig.requests_for("capture-trigger")[0];
    let first_urls = assert_images(first, &[(64, 48), (64, 48)], "initial feed default");
    let details: Vec<_> = user_content(first)
        .into_iter()
        .filter(|part| part["type"] == "input_image")
        .map(|part| part["detail"].clone())
        .collect();
    assert_eq!(
        details,
        vec![json!("high"), json!("high")],
        "the default feed detail is high"
    );
    assert_eq!(rig.target_version(), 1);
    let assembled = rig.target_assembled();
    let media = &assembled[0].data["media"][0];
    assert_eq!(
        media["window"],
        json!("preroll_ms"),
        "media window: {media}"
    );
    assert_eq!(media["unique"], json!(3), "media unique: {media}");
    assert_eq!(media["truncated"], json!(false), "media truncated: {media}");

    // Lower quality (90 -> 30) and detail high -> low: the next request carries
    // low detail hints and smaller JPEG payloads for both formats.
    rig.deliver("op");
    rig.settle(2);
    assert!(
        rig.refusals().is_empty(),
        "quality=30/detail=low accepted: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 2);
    assert_eq!(
        rig.target_config()["capture"]["feeds"][0]["quality"],
        json!(30)
    );
    assert_eq!(
        rig.target_config()["capture"]["feeds"][0]["detail"],
        json!("low")
    );
    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    let second = &rig.requests_for("capture-trigger")[1];
    let second_urls = assert_images(second, &[(64, 48), (64, 48)], "after quality/detail edit");
    let details: Vec<_> = user_content(second)
        .into_iter()
        .filter(|part| part["type"] == "input_image")
        .map(|part| part["detail"].clone())
        .collect();
    assert_eq!(
        details,
        vec![json!("low"), json!("low")],
        "the edited detail reaches the request"
    );
    assert!(
        second_urls
            .iter()
            .zip(&first_urls)
            .all(|(new, old)| new.len() < old.len()),
        "quality=30 encodes smaller JPEG URLs than the quality=90 default: old={:?} new={:?}",
        first_urls.iter().map(String::len).collect::<Vec<_>>(),
        second_urls.iter().map(String::len).collect::<Vec<_>>()
    );

    // max_frames=1 keeps only the newest frame of the 200ms@10fps window. The
    // round.assembled report shows the truncation, the flow format is skipped
    // with TooFewFrames, and the request still carries the raw image.
    rig.deliver("op");
    rig.settle(4);
    assert!(
        rig.refusals().is_empty(),
        "max_frames=1 accepted: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 3);
    assert_eq!(
        rig.target_config()["capture"]["feeds"][0]["max_frames"],
        json!(1)
    );
    rig.advance_to(13_000 * MS);
    rig.settle_target_round(3, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[2],
        &[(64, 48)],
        "after max_frames=1",
    );
    let assembled = rig.target_assembled();
    let media = &assembled[2].data["media"][0];
    assert_eq!(
        media["window"],
        json!("preroll_ms"),
        "media window: {media}"
    );
    assert_eq!(media["unique"], json!(1), "media unique: {media}");
    assert_eq!(media["filled"], json!(1), "media filled: {media}");
    assert_eq!(media["truncated"], json!(true), "media truncated: {media}");
    assert_eq!(media["complete"], json!(false), "media complete: {media}");
    let skipped = media["skipped_formats"]
        .as_array()
        .expect("skipped_formats array");
    assert_eq!(skipped.len(), 1, "only flow is skipped: {media}");
    assert_eq!(
        skipped[0][0],
        json!("flow"),
        "the skipped format is flow: {media}"
    );
    assert!(
        skipped[0][1]
            .as_str()
            .is_some_and(|reason| reason.contains("TooFewFrames")),
        "the flow skip names TooFewFrames: {media}"
    );
    let dropped_flow: Vec<_> = rig
        .events(EventKind::FrameDropped)
        .into_iter()
        .filter(|event| event.trigger == Some(rig.target) && event.data["format"] == "flow")
        .collect();
    assert_eq!(
        dropped_flow.len(),
        1,
        "one flow frame.dropped event: {dropped_flow:?}"
    );
    assert!(
        dropped_flow[0].data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("TooFewFrames")),
        "frame.dropped names TooFewFrames: {:?}",
        dropped_flow[0].data
    );

    // max_bytes=1 leaves no frame in the feed's window: the request carries no
    // image, the missing feed is named in the observation text and reported by
    // round.assembled, while the round still completes.
    rig.deliver("op");
    rig.settle(6);
    assert!(
        rig.refusals().is_empty(),
        "max_bytes=1 accepted: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 4);
    assert_eq!(
        rig.target_config()["capture"]["feeds"][0]["max_bytes"],
        json!(1)
    );
    rig.advance_to(14_000 * MS);
    rig.settle_target_round(4, "capture-trigger");
    let fourth = &rig.requests_for("capture-trigger")[3];
    assert_images(fourth, &[], "after max_bytes=1");
    assert!(
        request_text(fourth).contains("[host] feed 1: no frame in the requested window"),
        "the missing feed is named in the request text: {:?}",
        request_text(fourth)
    );
    let assembled = rig.target_assembled();
    let media = &assembled[3].data["media"][0];
    assert_eq!(
        media["window"],
        json!("preroll_ms"),
        "media window: {media}"
    );
    assert_eq!(media["planned"], json!(3), "media planned: {media}");
    assert_eq!(media["filled"], json!(0), "media filled: {media}");
    assert_eq!(media["unique"], json!(0), "media unique: {media}");
    assert_eq!(media["missing"], json!(3), "media missing: {media}");
    assert_eq!(media["complete"], json!(false), "media complete: {media}");
    assert_eq!(
        media["frame_offsets_us"],
        json!([]),
        "media frame_offsets_us: {media}"
    );
    assert_eq!(
        assembled[3].data["missing_feeds"],
        json!([1]),
        "missing_feeds: {:?}",
        assembled[3].data
    );
    let effective = rig.target_config();

    // Zero max_frames/max_bytes and quality=19 are all below the documented
    // bounds; the whole patch is refused and version/config stay at version 4.
    rig.deliver("op");
    rig.settle(8);
    assert_eq!(
        rig.refusals().len(),
        1,
        "zero feed bounds and quality=19 refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        effective,
        "the refused feed patch changes nothing"
    );
    assert_eq!(
        rig.target_version(),
        4,
        "the refused feed patch increments no version"
    );

    // quality=101 is above the 20..=100 range and is refused on its own.
    rig.deliver("op");
    rig.settle(9);
    assert_eq!(
        rig.refusals().len(),
        2,
        "quality=101 refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        effective,
        "the refused quality change edits nothing"
    );
    assert_eq!(rig.target_version(), 4);

    // The next round still has no image and the same missing-feed report.
    rig.advance_to(15_000 * MS);
    rig.settle_target_round(5, "capture-trigger");
    let fifth = &rig.requests_for("capture-trigger")[4];
    assert_images(fifth, &[], "after the refused feed edits");
    assert!(
        request_text(fifth).contains("[host] feed 1: no frame in the requested window"),
        "the refused edits leave the missing feed unchanged: {:?}",
        request_text(fifth)
    );
    let assembled = rig.target_assembled();
    let media = &assembled[4].data["media"][0];
    assert_eq!(media["planned"], json!(3), "media planned: {media}");
    assert_eq!(media["filled"], json!(0), "media filled: {media}");
    assert_eq!(media["missing"], json!(3), "media missing: {media}");
    assert_eq!(
        assembled[4].data["missing_feeds"],
        json!([1]),
        "missing_feeds: {:?}",
        assembled[4].data
    );
}

// ---------------------------------------------------------------------------
// 7. capture.budget.max_tokens: a one-token visual budget drops both unpinned
//    images on the next round with the documented degradation, while
//    max_tokens=0 is refused by the lower-bound validation and changes nothing.
// ---------------------------------------------------------------------------
#[test]
fn visual_token_budget_edit_drops_images_and_zero_is_refused() {
    let token_one = r#"set T2 {"capture":{"budget":{"max_tokens":1}}}"#;
    let token_zero = r#"set T2 {"capture":{"budget":{"max_tokens":0}}}"#;
    let mut rig = Rig::new(
        &["raw", "flow"],
        vec![
            vec![done()],
            vec![tg_step(token_one), done()],
            vec![done()],
            vec![tg_step(token_zero), done()],
            vec![done()],
        ],
    );
    rig.advance_to(11_000 * MS);
    rig.settle_target_round(1, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[0],
        &[(64, 48), (64, 48)],
        "unbounded visual budget",
    );
    assert_eq!(rig.target_version(), 1);
    assert!(rig.target_config()["capture"]["budget"]["max_tokens"].is_null());

    // max_tokens=1 is below the visual cost of one 64x48 high-detail image, so
    // both images are dropped as oldest unpinned images.
    rig.deliver("op");
    rig.settle(2);
    assert!(
        rig.refusals().is_empty(),
        "max_tokens=1 is accepted: {:?}",
        rig.refusals()
    );
    assert_eq!(rig.target_version(), 2);
    assert_eq!(
        rig.target_config()["capture"]["budget"]["max_tokens"],
        json!(1)
    );
    rig.advance_to(12_000 * MS);
    rig.settle_target_round(2, "capture-trigger");
    assert_images(&rig.requests_for("capture-trigger")[1], &[], "max_tokens=1");
    let assembled = rig.target_assembled();
    assert!(
        degraded(
            "the capture budget dropped 2 oldest unpinned image(s)",
            &assembled[1]
        ),
        "the visual budget drop is reported on round.assembled: {:?}",
        assembled[1].data["degraded"]
    );
    let media = &assembled[1].data["media"][0];
    assert_eq!(media["planned"], json!(3), "media planned: {media}");
    assert_eq!(media["filled"], json!(3), "media filled: {media}");
    assert_eq!(media["unique"], json!(3), "media unique: {media}");
    assert_eq!(
        assembled[1].data["missing_feeds"],
        json!([]),
        "missing_feeds: {:?}",
        assembled[1].data
    );
    let effective = rig.target_config();

    // max_tokens=0 violates the >= 1 lower bound; the edit is refused and the
    // following round keeps the same one-token budget behavior.
    rig.deliver("op");
    rig.settle(4);
    assert_eq!(
        rig.refusals().len(),
        1,
        "max_tokens=0 is refused: {:?}",
        rig.refusals().last()
    );
    assert_eq!(
        rig.target_config(),
        effective,
        "the zero visual budget changes nothing"
    );
    assert_eq!(rig.target_version(), 2);
    rig.advance_to(13_000 * MS);
    rig.settle_target_round(3, "capture-trigger");
    assert_images(
        &rig.requests_for("capture-trigger")[2],
        &[],
        "after the max_tokens=0 refusal",
    );
    let assembled = rig.target_assembled();
    assert!(
        degraded(
            "the capture budget dropped 2 oldest unpinned image(s)",
            &assembled[2]
        ),
        "the refused zero visual budget keeps the effective drop: {:?}",
        assembled[2].data["degraded"]
    );
    assert_eq!(
        rig.target_config()["capture"]["budget"]["max_tokens"],
        json!(1)
    );
}
