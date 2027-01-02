//! G-17/G-20: model active view control end to end.
//!
//! Every case drives the public Host API with a scripted model transport and a
//! geometry-reporting recording device. The assertions read the actual
//! `ModelRequest` objects the transport was given: pixels are decoded from the
//! data URL, format/ROI/window/timing/source come from the note the host
//! places directly behind the view image, and history/payload isolation is
//! checked against the next committed prefixes.
//!
//! Only `browser-host` can put a JPEG in the request. Tests that require
//! successful view delivery (including subsequent pure-view rounds) need
//! that feature. Refusals, expiration and missing frames also run without it.
#[cfg(feature = "browser-host")]
use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key};
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage, DeviceRequest, Failure,
        Frame, ImageGeometry, Rect, ResponseBody, Ticket,
    },
    contract::config::{
        BlockKind, BlockSpec, FeedSpec, FeedWindow, LatestWindow, RenewMode, RpmClass,
        SourceKind, TargetKind,
    },
    contract::{ConfigVersion, TriggerConfig},
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, scene},
    },
    obs::{EventBus, EventKind, ObsEvent},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const STEP_US: u64 = 2_000;
const W: u32 = 160;
const H: u32 = 120;
const VIEW_FEED_ID: u32 = hyperreactor_kernel::prompt::VIEW_FEED_ID;

fn small_scene() -> adapter::SceneInfo {
    small_scene_at(1.0)
}

fn small_scene_at(dpr: f64) -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: W, h: H, dpr };
    info
}

/// Deterministic pixels for a capture clip. A flat background encodes the
/// physical clip origin, and a small bright block moves with the capture
/// sequence so that flow / rgb / grid encoders have real change to encode.
fn clip_pixels(clip: Rect, sequence: u64) -> Vec<u8> {
    let (w, h) = (clip.width, clip.height);
    let mut out = vec![0u8; w as usize * h as usize * 4];
    let r = ((clip.x * 3) % 180 + 40) as u8;
    let g = ((clip.y * 2) % 180 + 40) as u8;
    let b = 70u8;
    let bw = (w / 5).max(4).min(w);
    let bh = (h / 4).max(3).min(h);
    let span = w.saturating_sub(bw).max(1);
    // One pixel per synthetic capture: successive pre-roll frames (a few
    // captures apart because the configured feed also samples) move well
    // inside flow's 15 px search radius.
    let bx = (sequence as u32) % span;
    let by = h.saturating_sub(bh) / 2;
    for y in 0..h {
        for x in 0..w {
            let moving = x >= bx && x < bx + bw && y >= by && y < by + bh;
            let i = 4 * (y as usize * w as usize + x as usize);
            let (rr, gg, bb) = if moving {
                // A textured patch: flat white has no unique block match, so
                // flow could not measure it. The texture is fixed relative to
                // the moving block.
                let v = (((x - bx) * 37 + (y - by) * 59) % 190 + 30) as u8;
                (v, v, v)
            } else {
                (r, g, b)
            };
            out[i] = rr;
            out[i + 1] = gg;
            out[i + 2] = bb;
            out[i + 3] = 255;
        }
    }
    out
}

/// A recording device whose capture replies report the geometry of the clip
/// the host asked for (device scale, dpr 1.0) and synthetic pixels whose
/// colour identifies that clip. It can be told to fail captures or to omit
/// geometry to exercise the fail-closed paths.
struct GeometryDevice {
    inner: Arc<RecordingDevice>,
    viewport: (u32, u32),
    dpr: f64,
    captures: Mutex<Vec<(CaptureRequest, u64)>>,
    pending: Mutex<HashMap<Ticket, (CaptureRequest, u64)>>,
    fail_captures: AtomicBool,
    report_geometry: AtomicBool,
    sequence: AtomicU64,
}

impl GeometryDevice {
    fn new(info: &adapter::SceneInfo) -> Arc<Self> {
        let inner = Arc::new(RecordingDevice::new(info.clone()));
        Arc::new(Self {
            inner,
            viewport: (info.viewport.w, info.viewport.h),
            dpr: info.viewport.dpr,
            captures: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            fail_captures: AtomicBool::new(false),
            report_geometry: AtomicBool::new(true),
            sequence: AtomicU64::new(0),
        })
    }

    fn fail_captures(&self, on: bool) {
        self.fail_captures.store(on, Ordering::SeqCst);
    }

    fn report_geometry(&self, on: bool) {
        self.report_geometry.store(on, Ordering::SeqCst);
    }

    fn captures(&self) -> Vec<(CaptureRequest, u64)> {
        self.captures.lock().unwrap().clone()
    }

    fn rewrite(&self, reply: &mut CaptureReply, request: &CaptureRequest, at_us: u64) {
        // A faithful adapter: `request.roi` is a CSS rectangle (or none for
        // the whole viewport). The device grid scales it by the requested
        // scale and the scene DPR, and reports the physical region back.
        let css = request.roi.unwrap_or(Rect {
            x: 0,
            y: 0,
            width: self.viewport.0,
            height: self.viewport.1,
        });
        let k = match request.scale {
            adapter::Scale::Device => self.dpr,
            adapter::Scale::Css => 1.0,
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
        let physical = Rect { x: origin.0, y: origin.1, width: size.0, height: size.1 };
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let geometry = if self.report_geometry.load(Ordering::SeqCst) {
            ImageGeometry::new(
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
            .ok()
        } else {
            None
        };
        *reply = CaptureReply {
            frame: Frame {
                w: size.0,
                h: size.1,
                format: "raw".to_owned(),
                bytes: clip_pixels(physical, sequence),
            },
            geometry,
            started_us: at_us,
            finished_us: at_us,
        };
    }
}

impl Device for GeometryDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        if let DeviceRequest::Capture(capture) = request {
            let ticket = self.inner.send(DeviceRequest::Capture(capture.clone()), now_us);
            self.pending
                .lock()
                .unwrap()
                .insert(ticket, (capture.clone(), now_us));
            self.captures.lock().unwrap().push((capture, now_us));
            ticket
        } else {
            self.inner.send(request, now_us)
        }
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = Vec::new();
        for message in self.inner.poll() {
            match message {
                DeviceMessage::Response(mut response) => {
                    if matches!(response.body, ResponseBody::Capture(_)) {
                        let request = self.pending.lock().unwrap().remove(&response.ticket);
                        if self.fail_captures.load(Ordering::SeqCst) {
                            response.body = ResponseBody::Failed(Failure {
                                code: "internal".to_owned(),
                                message: "scripted capture failure".to_owned(),
                            });
                        } else if let Some((request, at_us)) = request {
                            if let ResponseBody::Capture(reply) = &mut response.body {
                                self.rewrite(reply, &request, at_us);
                            }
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

struct Fixture {
    host: Host,
    device: Arc<GeometryDevice>,
    transport: ScriptedTransport,
    clock: Arc<ManualClock>,
    now: u64,
    next_slot: usize,
}

impl Fixture {
    fn new(scripts: Vec<Vec<Step>>) -> Self {
        Self::build(small_scene(), scripts)
    }

    #[cfg(feature = "browser-host")]
    fn with_dpr(dpr: f64, scripts: Vec<Vec<Step>>) -> Self {
        Self::build(small_scene_at(dpr), scripts)
    }

    fn build(info: adapter::SceneInfo, scripts: Vec<Vec<Step>>) -> Self {
        let device = GeometryDevice::new(&info);
        let mut config = HostConfig::default();
        config.security.policy = open_policy();
        config.tools.enabled = false;
        config.clock.start_us = NOW;
        let transport = ScriptedTransport::new(scripts);
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone() as Arc<dyn Device>);
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        deps.bus = EventBus::default();
        let host = Host::new(config, deps);
        let mut fixture = Self {
            host,
            device,
            transport,
            clock,
            now: NOW,
            next_slot: 0,
        };
        assert!(
            fixture.until(|f| f.host.scene().observed, 500),
            "the host observed the scene"
        );
        fixture
    }

    fn register(&mut self, ring: Ring, config: TriggerConfig) -> Handle {
        let slot = self.next_slot;
        self.next_slot += 1;
        self.host
            .register(slot, ring, Rights::ALL, Arc::new(config), self.now)
            .expect("the instance is registered")
    }

    /// A fixture whose route declares text only. The transport still records
    /// and scripts every request; only `capabilities` differs.
    fn text_only(scripts: Vec<Vec<Step>>) -> Self {
        let info = small_scene();
        let device = GeometryDevice::new(&info);
        let mut config = HostConfig::default();
        config.security.policy = open_policy();
        config.tools.enabled = false;
        config.clock.start_us = NOW;
        let transport = ScriptedTransport::new(scripts);
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone() as Arc<dyn Device>);
        deps.model = Some(Arc::new(TextOnlyTransport { inner: transport.clone() }));
        deps.clock = clock.clone();
        deps.bus = EventBus::default();
        let host = Host::new(config, deps);
        let mut fixture = Self {
            host,
            device,
            transport,
            clock,
            now: NOW,
            next_slot: 0,
        };
        assert!(fixture.until(|f| f.host.scene().observed, 500), "observed the scene");
        fixture
    }

    fn step(&mut self) {
        self.now += STEP_US;
        self.clock.set(self.now);
        self.host.step(self.now);
    }

    fn until(&mut self, done: impl Fn(&Self) -> bool, limit: usize) -> bool {
        for _ in 0..limit {
            self.step();
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(250));
        }
        false
    }

    fn settle(&mut self) -> bool {
        self.until(|f| f.host.rounds().is_empty() && f.host.llm_rounds().is_empty(), 20_000)
    }

    /// Advance until `n` more requests reached the transport and every round
    /// has ended.
    fn rounds(&mut self, n: usize) -> Vec<ModelRequest> {
        let target = self.transport.requests().len() + n;
        assert!(
            self.until(|f| f.transport.requests().len() >= target, 30_000),
            "expected {target} request(s), transport saw {}",
            self.transport.requests().len()
        );
        assert!(self.settle(), "the round(s) did not end");
        assert!(
            self.events(EventKind::RoundAborted).is_empty(),
            "no round aborted: {:?}",
            self.events(EventKind::RoundAborted)
        );
        self.transport.requests()[target - n..target].to_vec()
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn named(&self, name: &str) -> Vec<ObsEvent> {
        self.events(EventKind::Other(name.to_owned()))
    }
}

fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(hyperreactor_kernel::transport::TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

fn completed() -> Step {
    Step::Event(hyperreactor_kernel::transport::TransportEvent::Completed { usage: None })
}

fn text(delta: &str) -> Step {
    Step::Event(hyperreactor_kernel::transport::TransportEvent::TextDelta(delta.to_owned()))
}

fn latest_feed() -> FeedSpec {
    FeedSpec {
        id: 1,
        window: FeedWindow {
            latest: Some(LatestWindow { count: 1, max_age_ms: 1_500 }),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn periodic_config(first_ms: u64, period_ms: u64, view: bool) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = hyperreactor_kernel::contract::config::Protocol::Functions;
    config.inference.model = Some("test-vision".to_owned());
    config.inference.provider = Some("scripted".to_owned());
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "Observe, then act.".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".to_owned()];
    config.capture.feeds = vec![latest_feed()];
    config.view.enabled = view;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.context.follow = true;
    config.limits.max_fires = Some(50);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config
}

fn first_due_ms(fixture: &Fixture) -> u64 {
    fixture.now.div_ceil(1_000) + 100
}

fn suffix_content(request: &ModelRequest) -> Vec<Value> {
    request.input[request.input.len() - 1]["content"]
        .as_array()
        .expect("the trailing user message carries a content array")
        .clone()
}

fn suffix_text(content: &[Value]) -> String {
    content
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn suffix_images(content: &[Value]) -> Vec<String> {
    content
        .iter()
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

/// The note the host puts after an image (the `Image annotations ...` text).
#[cfg(feature = "browser-host")]
fn note_after(content: &[Value], image_index: usize) -> String {
    let mut texts = Vec::new();
    for part in &content[image_index + 1..] {
        match part["type"].as_str() {
            Some("input_text") => texts.push(part["text"].as_str().unwrap_or_default().to_owned()),
            Some("input_image") => break,
            _ => {}
        }
    }
    texts.join("\n")
}

#[cfg(feature = "browser-host")]
fn decoded_at(url: &str, width: u32, height: u32, x: u32, y: u32) -> [u8; 3] {
    use base64::Engine as _;
    use hyperreactor_kernel::media::codec::decode_jpeg;

    let raw = url
        .strip_prefix("data:image/jpeg;base64,")
        .expect("a JPEG data URL");
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .expect("base64 decodes");
    let rgba = decode_jpeg(&jpeg, width, height).expect("the view JPEG decodes at its advertised size");
    let i = 4 * (y as usize * width as usize + x as usize);
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

#[cfg(feature = "browser-host")]
fn close(a: u8, b: u8, tol: u8) -> bool {
    a.abs_diff(b) <= tol
}

#[cfg(feature = "browser-host")]
fn content_json(request: &ModelRequest) -> String {
    serde_json::to_string(&request.input).unwrap()
}

#[cfg(not(feature = "browser-host"))]
fn assert_encoding_miss(fixture: &Fixture, round: &ObsEvent, feed: u32) {
    assert!(round.round.is_some());
    let missing = fixture.events(EventKind::FrameMissing);
    assert!(missing.iter().any(|event| {
        event.round == round.round && event.trigger == round.trigger
            && event.data["feed"] == feed && event.data["count"] == 1
            && event.data["reason"] == "the prepared block could not be encoded for a request"
    }), "missing encoding failure for feed {feed} in {:?}: {missing:?}", round.round);
}

// These rounds use one image block. Both ends of the reported readiness
// window must name the selection of that block, even for a multi-frame view.
#[cfg(feature = "browser-host")]
fn assert_single_feed_window(fixture: &Fixture, feed: u32) {
    let assembled = fixture.events(EventKind::RoundAssembled).pop().unwrap();
    assert_eq!(assembled.data["media"][0]["feed"], feed);
    let feed = feed.to_string();
    let selected = fixture.events(EventKind::FrameSelected).into_iter().rev()
        .find(|e| e.trigger == assembled.trigger && e.seq < assembled.seq && e.data["feed"] == feed)
        .expect("the feed was selected before assembly");
    let timeline = fixture.named("round.timeline").into_iter()
        .find(|e| e.round == assembled.round).expect("timeline of the assembled round");
    assert_eq!(timeline.data["capture_start_us"], selected.at_us);
    assert_eq!(timeline.data["capture_end_us"], selected.at_us);
}

fn assert_default_feed(fixture: &Fixture, content: &[Value]) {
    let rounds = fixture.events(EventKind::RoundAssembled);
    let round = rounds.last().expect("next request assembled");
    assert_eq!(round.data["media"][0]["feed"], 1);
    assert_eq!(round.data["media"][0]["filled"], 1);
    let images = suffix_images(content);
    #[cfg(feature = "browser-host")]
    {
        assert_eq!(images.len(), 1, "only the configured feed is sent");
        let rgb = decoded_at(&images[0], W, H, 1, 1);
        assert!(close(rgb[0], 40, 8) && close(rgb[1], 40, 8) && close(rgb[2], 70, 8),
            "default full viewport: {rgb:?}");
    }
    #[cfg(not(feature = "browser-host"))]
    {
        assert!(images.is_empty());
        assert_encoding_miss(fixture, round, 1);
    }
}

#[cfg(not(feature = "browser-host"))]
#[test]
fn an_accepted_view_without_a_jpeg_encoder_aborts_instead_of_sending_a_substitute() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("must not be sent"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    let first = fixture.rounds(1);
    assert_default_feed(&fixture, &suffix_content(&first[0]));
    assert_eq!(fixture.named("view.armed").len(), 1);
    assert!(fixture.until(|f| !f.events(EventKind::RoundAborted).is_empty() && f.host.rounds().is_empty(), 2000));
    let aborted = fixture.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(aborted[0].data["reason"].as_str().unwrap().contains("ViewUnavailable"));
    // Serving binds the reservation to a round before encoding and assembly.
    let served = fixture.named("view.served");
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].round, aborted[0].round);
    assert!(fixture.device.captures().iter().any(|(request, _)| {
        request.roi == Some(Rect { x: 40, y: 30, width: 32, height: 24 })
    }));
    assert_encoding_miss(&fixture, &aborted[0], VIEW_FEED_ID);
    assert_eq!(fixture.events(EventKind::RoundAssembled).len(), 1);
    assert_eq!(fixture.transport.requests().len(), 1);
}

// ---------------------------------------------------------------------------
// 1. ROI: pixels, format, time, source and ephemeral isolation
// ---------------------------------------------------------------------------

#[cfg(feature = "browser-host")]
#[test]
fn a_roi_view_reaches_the_next_actual_request_and_never_enters_the_committed_branch() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":600}}"#,
            ),
            completed(),
        ],
        vec![text("I can see the ROI."), completed()],
        vec![text("Back to the main view."), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let trigger = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    let label = fixture.host.trigger_label(trigger);

    let first = fixture.rounds(1);
    let first_content = suffix_content(&first[0]);
    let mut first_images = suffix_images(&first_content);
    assert_eq!(first_images.len(), 1);
    assert!(suffix_text(&first_content).contains("Image annotations"));
    assert_single_feed_window(&fixture, 1);

    // The original feed still has a usable staged block, but this round
    // replaces it with the view. Its timestamp must not enter the window.
    let generation = fixture.host.scene().generation;
    fixture.host.staged_for_mut(trigger).unwrap().install(PreparedBlock {
        feed: capture_feed_key(1),
        sample: PreparedSample::Images(vec![PreparedImage {
            url: first_images.pop().unwrap(),
            width: W,
            height: H,
            pinned: false,
            captured_us: fixture.now,
            annotations: Vec::new(),
        }]),
        prepared_us: fixture.now,
        generation,
    });

    let second = fixture.rounds(1);
    let req = &second[0];
    let content = suffix_content(req);
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1, "the ROI view is the only observation in the next payload");
    let image_index = content
        .iter()
        .position(|part| part["image_url"].is_string())
        .unwrap();
    let note = note_after(&content, image_index);
    assert!(note.contains("kind=view clickable=false"), "payload note: {note}");
    assert!(note.contains("ephemeral=true"), "payload note: {note}");
    assert!(note.contains("mode=roi"), "payload note: {note}");
    assert!(note.contains("format=raw"), "payload note: {note}");
    assert!(note.contains("window=latest(count=1,max_age_ms=600)"), "payload note: {note}");
    assert!(note.contains(&format!("source={label}")), "payload note: {note}");
    assert!(note.contains("round="), "payload note: {note}");
    assert!(note.contains("captured_us="), "payload note: {note}");
    assert!(note.contains(&format!("anchor_us={}", (due + 1_000) * 1_000)), "payload note: {note}");
    assert!(note.contains("planned=1; filled=1; complete=true"), "payload note: {note}");
    // Pixels: the device painted the requested physical clip (40,30,32x24)
    // with R=(x*3)%180+40=160, G=(y*2)%180+40=100, B=70. The decoded JPEG at
    // that exact size must show that background, not the 160x120 full view.
    let rgb = decoded_at(&images[0], 32, 24, 1, 1);
    assert!(
        close(rgb[0], 160, 8) && close(rgb[1], 100, 8) && close(rgb[2], 70, 8),
        "the ROI JPEG shows the requested clip's pixels: {rgb:?}"
    );
    let captured_clips: Vec<_> = fixture
        .device
        .captures()
        .into_iter()
        .map(|(request, _)| request)
        .collect();
    assert!(
        captured_clips.iter().any(|request| {
            request.roi == Some(Rect { x: 40, y: 30, width: 32, height: 24 })
                && request.scale == adapter::Scale::Device
        }),
        "the device was actually asked for the ROI: {captured_clips:?}"
    );
    // The served event records the same round that received the view.
    let served = fixture.named("view.served");
    assert_eq!(served.len(), 1, "{served:?}");
    assert_eq!(served[0].data["mode"], "roi");
    assert_eq!(served[0].data["format"], "raw");
    assert_single_feed_window(&fixture, VIEW_FEED_ID);
    fixture.host.staged_for_mut(trigger).unwrap().clear();
    // A third round (round 2's commit became its prefix) is back on the
    // configured feed, and the committed history never carried the view URL.
    let third = fixture.rounds(1);
    assert_single_feed_window(&fixture, 1);
    let req3 = &third[0];
    let content3 = suffix_content(req3);
    let images3 = suffix_images(&content3);
    assert_eq!(images3.len(), 1);
    assert_ne!(images3[0], images[0]);
    let image3_index = content3.iter().position(|part| part["image_url"].is_string()).unwrap();
    assert!(!note_after(&content3, image3_index).contains("view observation"), "the default recipe has no view note");
    let rgb3 = decoded_at(&images3[0], W, H, 1, 1);
    assert!(
        close(rgb3[0], 40, 8) && close(rgb3[1], 40, 8) && close(rgb3[2], 70, 8),
        "the following default frame is the full viewport again: {rgb3:?}"
    );
    let history3 = content_json(req3);
    assert!(!history3.contains(&images[0]), "the ephemeral ROI JPEG never enters the committed prefix");
    assert!(history3.contains("ephemeral view observation omitted from committed history: mode=roi; format=raw"), "the branch keeps only a short omission note");
    assert!(history3.contains(&format!("source={label}")), "the omission note names the source");
    // The configured recipe is untouched by the view round.
    let config = fixture.host.kernel().config(trigger).unwrap().clone();
    assert_eq!(config.capture.feeds, vec![latest_feed()]);
    assert!(config.view.enabled);
}

// ---------------------------------------------------------------------------
// 2. Flow over a pre-rolled window: encoded image, FPS, times, source
// ---------------------------------------------------------------------------

#[cfg(feature = "browser-host")]
#[test]
fn a_flow_view_with_a_preroll_window_delivers_the_encoded_temporal_image_and_its_times() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"flow","window":{"kind":"preroll","preroll_ms":300,"fps":10}}"#,
            ),
            completed(),
        ],
        vec![text("flow seen"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let trigger = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    let label = fixture.host.trigger_label(trigger);
    fixture.rounds(1);
    let second = fixture.rounds(1);
    let req = &second[0];
    let content = suffix_content(req);
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1);
    let image_index = content.iter().position(|part| part["image_url"].is_string()).unwrap();
    let note = note_after(&content, image_index);
    assert!(note.contains("mode=flow"), "note: {note}");
    assert!(note.contains("format=flow"), "note: {note}");
    assert!(note.contains("window=preroll_ms=300 fps=10"), "note: {note}");
    assert!(note.contains(&format!("source={label}")), "note: {note}");
    assert!(note.contains("planned=4; filled=4; complete=true"), "note: {note}");
    // Four instants, one frame period apart, each within the half-period the
    // timeline accepts of its theoretical position (the stepped host clock and
    // the pre-roll lead decide the exact captured microseconds).
    let offsets: Vec<i64> = note
        .split("frame_offsets_us=[")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("frame offsets in the payload note")
        .split(',')
        .map(|part| part.trim().parse::<i64>().expect("an integer offset"))
        .collect();
    assert_eq!(offsets.len(), 4, "four sampled instants relative to the deadline: {note}");
    for (offset, target) in offsets.iter().zip([-300_000i64, -200_000, -100_000, 0]) {
        assert!(offset.abs_diff(target) <= 50_000, "offset {offset} is within half a 10 FPS period of {target}: {note}");
    }
    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]), "the instants are strictly ordered: {offsets:?}");
    assert!(note.contains("ephemeral=true"), "note: {note}");
    // The real flow encoder ran: its base annotation is produced by the flow
    // encoder ("latest frame with flow arrows of seq=A -> seq=B"), never by
    // the raw encoder ("raw copy of the latest frame").
    assert!(
        note.contains("flow arrows of seq=") && note.contains("kind=base clickable=true"),
        "the payload image carries the flow encoder's own annotation: {note}"
    );
    let media = fixture.events(EventKind::RoundAssembled);
    let assembled = media.last().expect("round assembled");
    assert_eq!(assembled.data["view"]["mode"], "flow");
    assert_eq!(assembled.data["view"]["format"], "flow");
    assert_eq!(assembled.data["view"]["window"], "preroll_ms=300 fps=10");
    let view_report = assembled.data["media"]
        .as_array()
        .unwrap()
        .iter()
        .find(|report| report["feed"] == json!(VIEW_FEED_ID))
        .expect("the view feed is accounted in the round's media report");
    assert_eq!(view_report["window"], "preroll_ms");
    assert_eq!(view_report["planned"], 4);
    assert_eq!(view_report["filled"], 4);
    assert_eq!(view_report["complete"], true);
    assert_eq!(view_report["anchor_us"], json!((due + 1_000) * 1_000));
    assert_eq!(view_report["frame_times_us"].as_array().unwrap().len(), 4);
    assert_single_feed_window(&fixture, VIEW_FEED_ID);
    // The captures were requested with the pre-roll lead and none after the deadline.
    let deadline = (due + 1_000) * 1_000;
    let captures: Vec<_> = fixture
        .device
        .captures()
        .into_iter()
        .filter(|(request, at_us)| {
            *at_us <= deadline
                && request.roi.is_none_or(|roi| {
                    roi.x == 0 && roi.y == 0 && roi.width == W && roi.height == H
                })
        })
        .collect();
    assert!(captures.len() >= 4, "pre-roll captures were issued before the deadline: {captures:?}");
    assert!(captures.iter().any(|(_, at_us)| *at_us < deadline), "at least one capture started before the deadline");
    // The default feed did run for round 1 only; it is absent from round 2's suffix.
    assert_eq!(fixture.events(EventKind::RoundAborted).len(), 0);
}

// ---------------------------------------------------------------------------
// 3. Parameter validation: explicit refusal, no arming, no payload change
// ---------------------------------------------------------------------------

#[test]
fn invalid_view_requests_are_explicitly_refused_and_never_arm_or_change_the_next_payload() {
    let mut script = Vec::new();
    let bad = [
        ("bad1", r#"{"window":{"kind":"latest","count":1,"max_age_ms":200}}"#, "mode is required"),
        ("bad2", r#"{"mode":"zoom","window":{"kind":"latest","count":1,"max_age_ms":200}}"#, "unsupported view mode `zoom`"),
        ("bad3", r#"{"mode":"roi","window":{"kind":"latest","count":1,"max_age_ms":200}}"#, "roi is required for mode=roi"),
        ("bad4", r#"{"mode":"roi","roi":{"x":150,"y":10,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":200}}"#, "outside the observed physical viewport"),
        ("bad5", r#"{"mode":"roi","roi":{"x":10,"y":10,"w":32,"h":24},"window":{"kind":"range","range_ms":[-300,0]}}"#, "window.fps is required"),
        ("bad6", r#"{"mode":"flow","window":{"kind":"range","range_ms":[-300,0],"fps":31}}"#, "window.fps must be between 0.1 and 30"),
        ("bad7", r#"{"mode":"flow","window":{"kind":"range","range_ms":[-100,100],"fps":10}}"#, "must end at or before the next round anchor"),
        ("bad8", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":200},"ttl_ms":999999}"#, "ttl_ms must be between 1 and 5000"),
        ("bad9", r#"{"mode":"burst_grid","window":{"kind":"range","range_ms":[-200,0],"fps":10}}"#, "needs at least 4 frames"),
        ("bad10", r#"{"mode":"flow","window":{"kind":"latest","count":2,"max_age_ms":200}}"#, "needs window.kind=range or preroll"),
        ("bad11", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":200},"roi":{"x":0,"y":0,"w":1,"h":1}}"#, "roi is only valid for mode=roi"),
        ("bad12", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":200},"ttl_turns":3}"#, "ttl_turns must be between 1 and 2"),
        ("bad13", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":200},"surprise":1}"#, "unknown view field `surprise`"),
    ];
    // Four view calls per round (the per-round cap) and four rounds. A benign
    // `click` in each round ends the pure-observation stance, so the limit
    // never masks the parameter refusal under test.
    let mut chunks = bad.chunks(4);
    while let Some(chunk) = chunks.next() {
        let mut steps = Vec::new();
        for (index, (id, args, _)) in chunk.iter().enumerate() {
            if index == 0 {
                steps.push(call("act", "click", r#"{"x":5,"y":5}"#));
            }
            steps.push(call(id, "view", args));
        }
        steps.push(text("done"));
        steps.push(completed());
        script.push(steps);
    }
    script.push(vec![text("plain"), completed()]);
    let mut fixture = Fixture::new(script);
    let due = first_due_ms(&fixture);
    let mut config = periodic_config(due, 1_000, true);
    config.view.max_pure_rounds = 8;
    fixture.register(Ring::Reactor, config);
    for _ in 0..4 {
        fixture.rounds(1);
    }
    assert!(fixture.named("view.armed").is_empty(), "no invalid request arms a view");
    assert!(fixture.named("view.served").is_empty());
    let refused = fixture.named("intent.refused");
    assert_eq!(refused.len(), bad.len(), "each invalid call is refused: {refused:?}");
    let reasons = refused
        .iter()
        .map(|event| event.data["reason"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    for (_, _, expected) in bad {
        assert!(reasons.contains(expected), "missing refusal `{expected}` in:\n{reasons}");
    }
    assert!(
        refused.iter().all(|event| event.data["op"] == "view"),
        "all refusals are the view tool: {refused:?}"
    );
    let last = fixture.rounds(1);
    let content = suffix_content(&last[0]);
    assert!(!suffix_text(&content).contains("view observation"), "a refused view never leaves a note or image");
    assert_default_feed(&fixture, &content);
    assert!(!suffix_text(&content).contains("mode=roi"), "no view metadata leaked into the trailing payload");
}

// ---------------------------------------------------------------------------
// 4. TTL, pure observation limit, recovery after acting
// ---------------------------------------------------------------------------

#[test]
fn a_view_past_its_ttl_decays_to_the_default_recipe_and_the_next_request_proves_it() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":300},"ttl_ms":400}"#,
            ),
            completed(),
        ],
        vec![text("ttl passed"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    // 400 ms TTL runs out long before the next 1 s slot.
    assert!(
        fixture.until(|f| f.named("view.decayed").iter().any(|event| event.data["reason"] == "ttl expired"), 1000),
        "the armed view decayed on TTL"
    );
    let decayed = fixture.named("view.decayed");
    assert_eq!(decayed.len(), 1, "{decayed:?}");
    assert_eq!(decayed[0].data["mode"], "wide");
    assert_eq!(decayed[0].data["ttl_ms"], 400);
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    assert!(!suffix_text(&content).contains("view observation"));
    assert_default_feed(&fixture, &content);
    #[cfg(feature = "browser-host")]
    assert_single_feed_window(&fixture, 1);
}

#[cfg(feature = "browser-host")]
#[test]
fn consecutive_pure_view_rounds_are_cut_off_until_the_model_acts() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("v2", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("v3", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("a1", "click", r#"{"x":5,"y":5}"#), call("v4", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("acted and looked"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    fixture.rounds(1);
    let third = fixture.rounds(1);
    // Round 3 carries the view armed by round 2 and its own new view is refused.
    let content3 = suffix_content(&third[0]);
    let images3 = suffix_images(&content3);
    assert_eq!(images3.len(), 1);
    let rgb3 = decoded_at(&images3[0], 32, 24, 1, 1);
    assert!(close(rgb3[0], 160, 8) && close(rgb3[1], 100, 8), "round 3 sees round 2's ROI: {rgb3:?}");
    let refused = fixture.named("intent.refused");
    assert_eq!(refused.len(), 1, "only the third pure view call is refused: {refused:?}");
    assert!(
        refused[0].data["reason"].as_str().unwrap().contains("pure view round limit reached"),
        "{refused:?}"
    );
    assert_eq!(fixture.named("view.armed").len(), 2, "rounds 1 and 2 armed; round 3's pure-limit call did not");
    // Round 4: an action (click) ends the pure stance, so the view after it is accepted.
    let fourth = fixture.rounds(1);
    let content4 = suffix_content(&fourth[0]);
    assert_eq!(suffix_images(&content4).len(), 1);
    assert!(!suffix_text(&content4).contains("view observation"));
    assert_eq!(fixture.named("view.armed").len(), 3, "the view after the action is accepted");
    // Round 5 receives the view armed by round 4's accepted call.
    let fifth = fixture.rounds(1);
    let content5 = suffix_content(&fifth[0]);
    let images5 = suffix_images(&content5);
    assert_eq!(images5.len(), 1);
    let rgb5 = decoded_at(&images5[0], 32, 24, 1, 1);
    assert!(close(rgb5[0], 160, 8) && close(rgb5[1], 100, 8), "round 5 receives the post-action ROI: {rgb5:?}");
}

// ---------------------------------------------------------------------------
// 5. Permission, version, scene, ring and isolation
// ---------------------------------------------------------------------------

#[test]
fn a_revoked_view_permission_decays_the_reservation_and_stops_the_next_round_before_a_request() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("cannot view"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let trigger = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    assert!(fixture.named("view.armed").len() == 1);
    assert!(fixture.host.kernel_mut().revoke(None, trigger, Rights::VIEW, |_, _, _| true));
    assert!(
        fixture.until(|f| f.named("view.decayed").iter().any(|event| event.data["reason"] == "view permission revoked"), 50),
        "revocation decays immediately"
    );
    let decayed = fixture.named("view.decayed");
    assert_eq!(decayed.len(), 1, "{decayed:?}");
    assert_eq!(decayed[0].trigger, Some(trigger));
    assert_eq!(decayed[0].data["mode"], "roi");
    // The menu filter no longer offers `view` to this Trigger.
    let allowed = hyperreactor_kernel::host::assembly::allowed_core_names(
        &fixture.host,
        trigger,
        Ring::Reactor,
        hyperreactor_kernel::inference::Protocol::Functions,
    );
    assert!(!allowed.contains("view"), "view is removed from the core menu after revocation: {allowed:?}");
    // The next periodic round cannot observe at all without VIEW: the kernel
    // refuses the frame block, assembly fails explicitly, and no request is
    // sent (so neither the stale ROI view nor the configured recipe leaks out).
    let before = fixture.transport.requests().len();
    assert!(
        fixture.until(|f| f.events(EventKind::RoundAborted).len() == 1 && f.host.rounds().is_empty() && f.host.llm_rounds().is_empty(), 2000),
        "the next round aborts"
    );
    assert_eq!(fixture.transport.requests().len(), before, "no model request is sent after VIEW is revoked");
    let aborted = fixture.events(EventKind::RoundAborted);
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("Denied"), "the round fails as denied, not with a substitute image: {reason}");
    assert!(fixture.named("view.served").is_empty(), "the revoked view was never served");
}

#[cfg(feature = "browser-host")]
#[test]
fn view_is_not_offered_or_executable_when_config_disables_it_and_other_triggers_are_untouched() {
    let mut fixture = Fixture::new(vec![
        // Period 1: A is disabled and plain; B is enabled and arms its own ROI view.
        vec![text("A plain"), completed()],
        vec![call("b1", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        // Period 2: A's view call is refused; B receives its ROI view.
        vec![call("a-view", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), text("A refused"), completed()],
        vec![text("B sees its own ROI"), completed()],
        // Period 3: both are back on their configured recipes (B's view was one-shot).
        vec![text("A still plain"), completed()],
        vec![text("B back to default"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let disabled = fixture.register(Ring::Reactor, periodic_config(due, 1_000, false));
    let enabled = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    assert_eq!(disabled.slot(), 0);
    assert_eq!(enabled.slot(), 1);

    fixture.rounds(2);
    let requests = fixture.transport.requests();
    assert_eq!(requests.len(), 2, "two requests for the first period");
    assert!(!request_has_tool(&requests[0], "view"), "disabled Trigger is not shown the view tool");
    assert!(request_has_tool(&requests[1], "view"), "enabled Trigger is shown the view tool");
    let armed = fixture.named("view.armed");
    assert_eq!(armed.len(), 1);
    assert_eq!(armed[0].trigger, Some(enabled));

    fixture.rounds(2);
    let requests = fixture.transport.requests();
    assert_eq!(requests.len(), 4);
    // A: no view tool, no view image, full default frame.
    assert!(!request_has_tool(&requests[2], "view"));
    let content_a = suffix_content(&requests[2]);
    assert!(!suffix_text(&content_a).contains("view observation"));
    let images_a = suffix_images(&content_a);
    assert_eq!(images_a.len(), 1);
    let rgb_a = decoded_at(&images_a[0], W, H, 1, 1);
    assert!(close(rgb_a[0], 40, 8) && close(rgb_a[1], 40, 8), "A's default frame is untouched: {rgb_a:?}");
    // B: the ROI image from its own armed view.
    let content_b = suffix_content(&requests[3]);
    let images_b = suffix_images(&content_b);
    assert_eq!(images_b.len(), 1);
    let rgb_b = decoded_at(&images_b[0], 32, 24, 1, 1);
    assert!(close(rgb_b[0], 160, 8) && close(rgb_b[1], 100, 8), "B receives its own ROI: {rgb_b:?}");
    let note_b = note_after(&content_b, content_b.iter().position(|part| part["image_url"].is_string()).unwrap());
    assert!(note_b.contains(&format!("source={}", fixture.host.trigger_label(enabled))), "B's note names B: {note_b}");
    // The disabled Trigger's call was refused explicitly as not enabled.
    let refused = fixture.named("intent.refused");
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].trigger, Some(disabled));
    assert!(refused[0].data["reason"].as_str().unwrap().contains("view is not enabled"));
    assert_eq!(fixture.named("view.armed").len(), 1, "the refused call did not arm anything");

    fixture.rounds(2);
    let requests = fixture.transport.requests();
    assert_eq!(requests.len(), 6);
    for req in &requests[4..6] {
        let content = suffix_content(req);
        let notes = suffix_text(&content);
        assert!(!notes.contains("view observation"), "both Triggers are back on their configured recipes");
        let images = suffix_images(&content);
        assert_eq!(images.len(), 1);
        let rgb = decoded_at(&images[0], W, H, 1, 1);
        assert!(close(rgb[0], 40, 8) && close(rgb[1], 40, 8));
    }
}

fn request_has_tool(request: &ModelRequest, name: &str) -> bool {
    request
        .tools
        .as_ref()
        .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
}

#[cfg(feature = "browser-host")]
#[test]
fn ring_two_can_use_the_dedicated_view_tool_only_for_its_own_trigger() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("ring2 saw it"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let trigger = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    let first = fixture.rounds(1);
    let names: Vec<String> = first[0]
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    assert!(names.contains(&"view".to_owned()), "Ring 2 receives the dedicated view entry: {names:?}");
    assert!(!names.contains(&"define".to_owned()), "Ring 2 still has no publisher tool");
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1);
    let rgb = decoded_at(&images[0], 32, 24, 1, 1);
    assert!(close(rgb[0], 160, 8) && close(rgb[1], 100, 8));
    assert_eq!(fixture.named("view.served")[0].trigger, Some(trigger));
}

// ---------------------------------------------------------------------------
// 6. Fail closed: an accepted view that cannot be delivered sends nothing
// ---------------------------------------------------------------------------

#[test]
fn an_accepted_preroll_view_whose_frames_fail_is_not_replaced_by_the_old_recipe() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"flow","window":{"kind":"preroll","preroll_ms":300,"fps":10}}"#,
            ),
            completed(),
        ],
        vec![text("must not be sent"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 1);
    // From now on the device fails every capture: the pre-roll window for the
    // accepted view cannot be built. The next round must fail before a request
    // is assembled, never fall back to the configured full-view frame.
    fixture.device.fail_captures(true);
    let before = fixture.transport.requests().len();
    assert!(
        fixture.until(|f| f.host.rounds().is_empty() && f.events(EventKind::RoundAborted).len() == 1, 30_000),
        "the next round aborts"
    );
    assert_eq!(fixture.transport.requests().len(), before, "no request was sent for the unavailable view");
    let aborted = fixture.events(EventKind::RoundAborted);
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("ViewUnavailable"), "the aborted round names the view failure: {reason}");
    assert!(reason.contains("no prepared block") || reason.contains("no freshly prepared"), "{reason}");
    // No silent old-recipe image: nothing reached the transport, and the only
    // frame events name the reserved view feed.
    let missing = fixture.events(EventKind::FrameMissing);
    assert!(missing.iter().any(|event| event.data["feed"] == json!(VIEW_FEED_ID)), "{missing:?}");
}

struct TextOnlyTransport {
    inner: ScriptedTransport,
}

impl ModelTransport for TextOnlyTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.inner.stream_into(req, cancel, sink);
    }
    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::text_only())
    }
}

#[test]
fn a_text_only_route_refuses_view_before_arming_it() {
    let mut fixture = Fixture::text_only(vec![
        vec![
            call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#),
            completed(),
        ],
    ]);
    let due = first_due_ms(&fixture);
    // The route declares no image input. A model still holding the tool (the
    // menu is not a permission) gets an explicit capability refusal.
    let mut config = periodic_config(due, 1_000, true);
    config.capture.feeds.clear();
    fixture.register(Ring::Reactor, config);
    let first = fixture.rounds(1);
    let _ = first;
    assert!(fixture.named("view.armed").is_empty(), "the view was not accepted");
    assert!(fixture.named("view.served").is_empty());
    let refused = fixture.named("intent.refused");
    assert_eq!(refused.len(), 1, "{refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("declares no image input"), "the refusal names the missing capability: {reason}");
}

#[cfg(feature = "browser-host")]
#[test]
fn a_range_window_at_ten_fps_serves_three_instants_and_ttl_turns_two_serves_exactly_two_rounds() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"wide","window":{"kind":"range","range_ms":[-200,0],"fps":10},"ttl_turns":2}"#,
            ),
            completed(),
        ],
        vec![text("first range view"), completed()],
        vec![text("second range view"), completed()],
        vec![text("back to default"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    // Round 2 and round 3 both receive the same armed range view (ttl_turns=2).
    for round in [2usize, 3usize] {
        let next = fixture.rounds(1);
        let content = suffix_content(&next[0]);
        let images = suffix_images(&content);
        assert_eq!(images.len(), 1, "round {round} carries the view image");
        let index = content.iter().position(|part| part["image_url"].is_string()).unwrap();
        let note = note_after(&content, index);
        assert!(note.contains("mode=wide"), "round {round}: {note}");
        assert!(note.contains("window=range_ms=[-200,0] fps=10"), "round {round}: {note}");
        assert!(note.contains("planned=3; filled=3; complete=true"), "round {round}: {note}");
        assert!(note.contains("ephemeral=true"), "round {round}: {note}");
        let offsets: Vec<i64> = note
            .split("frame_offsets_us=[")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("offsets in the note")
            .split(',')
            .map(|part| part.trim().parse::<i64>().expect("integer offset"))
            .collect();
        assert_eq!(offsets.len(), 3, "round {round}: {note}");
        for (offset, target) in offsets.iter().zip([-200_000i64, -100_000, 0]) {
            assert!(offset.abs_diff(target) <= 50_000, "round {round}: offset {offset} within half a 10 FPS period of {target}: {note}");
        }
        let rgb = decoded_at(&images[0], W, H, 1, 1);
        assert!(close(rgb[0], 40, 8) && close(rgb[1], 40, 8) && close(rgb[2], 70, 8), "round {round}: {rgb:?}");
    }
    let decayed = fixture.named("view.decayed");
    assert_eq!(decayed.len(), 1, "the second served round spent the reservation: {decayed:?}");
    assert_eq!(decayed[0].data["reason"], "turn budget spent");
    assert_eq!(decayed[0].data["mode"], "wide");
    assert_eq!(fixture.named("view.served").len(), 2);
    // F3: the served event and the spent-budget decay must report the same
    // remaining_turns for the final consumed turn (0, not the pre-spend 1).
    let served = fixture.named("view.served");
    assert_eq!(served[0].data["remaining_turns"], json!(1));
    assert_eq!(served[1].data["remaining_turns"], json!(0));
    assert_eq!(decayed[0].data["remaining_turns"], json!(0), "the decay audit reports the spent count");
    // Round 4 falls back to the configured full-view feed with its own encoder note.
    let fourth = fixture.rounds(1);
    let content = suffix_content(&fourth[0]);
    assert!(!suffix_text(&content).contains("view observation"));
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1);
    let index = content.iter().position(|part| part["image_url"].is_string()).unwrap();
    assert!(note_after(&content, index).contains("raw copy of the latest frame"), "the configured feed's raw frame is back");
}

#[cfg(feature = "browser-host")]
#[test]
fn a_new_view_token_never_consumes_an_old_tokens_prepared_block() {
    const PERIOD_MS: u64 = 100;
    const PERIOD_US: u64 = PERIOD_MS * 1_000;
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "a1",
                "view",
                r#"{"mode":"wide","window":{"kind":"preroll","preroll_ms":100,"fps":10},"ttl_turns":2}"#,
            ),
            completed(),
        ],
        vec![
            Step::Wait(Duration::from_secs(2)),
            call(
                "b1",
                "view",
                r#"{"mode":"wide","window":{"kind":"preroll","preroll_ms":200,"fps":10}}"#,
            ),
            completed(),
        ],
        vec![
            text("a stale block must not start a third request"),
            completed(),
        ],
    ]);
    let due = first_due_ms(&fixture);
    let mut trigger = periodic_config(due, PERIOD_MS, true);
    trigger.context.follow = false;
    trigger.schedule.max_inflight = Some(4);
    fixture.register(Ring::Reactor, trigger);
    fixture.rounds(1);

    let deadline3_us = due * 1_000 + 2 * PERIOD_US;
    let target = deadline3_us - 4_000;
    let mut guard = 0;
    while fixture.transport.requests().len() < 2 && guard < 10_000 {
        fixture.step();
        guard += 1;
    }
    assert_eq!(
        fixture.transport.requests().len(),
        2,
        "the second model round requested"
    );
    let wait_started = std::time::Instant::now();
    while fixture.now < target && guard < 20_000 {
        fixture.step();
        guard += 1;
    }
    assert_eq!(
        fixture.now, target,
        "the fixture reached the step before the due round"
    );
    assert_eq!(
        fixture.named("view.armed").len(),
        1,
        "B must still be pending its delayed stream step"
    );
    let view_feed = VIEW_FEED_ID.to_string();
    assert!(
        fixture
            .events(EventKind::FrameSelected)
            .iter()
            .any(|event| event.data["feed"] == view_feed.as_str()
                && event.data["deadline_us"] == json!(deadline3_us)),
        "A's block for the next deadline was selected before B arrived"
    );

    let remaining =
        Duration::from_secs(2).saturating_sub(wait_started.elapsed()) + Duration::from_millis(40);
    std::thread::sleep(remaining);
    // At D-2ms the drive's plan still runs with A pending; llm::pump then
    // accepts B and replaces A's pending reservation.
    fixture.step();
    assert_eq!(fixture.now, deadline3_us - 2_000);
    assert_eq!(
        fixture.named("view.armed").len(),
        2,
        "B armed in the step immediately before the due round"
    );

    // The due round dispatches before the next plan can purge A's prepared
    // block. B's token has no prepared block yet and must fail closed instead
    // of taking A's block.
    fixture.step();
    assert_eq!(fixture.now, deadline3_us);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        fixture.transport.requests().len(),
        2,
        "round 3 must not receive A's prepared block under B's token"
    );
}

#[test]
fn an_accepted_preroll_view_without_device_reported_geometry_fails_closed() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"wide","window":{"kind":"preroll","preroll_ms":100,"fps":10}}"#,
            ),
            completed(),
        ],
        vec![text("must not be sent"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 1);
    // Frames without device-reported geometry cannot be handed to a round
    // that asked for a physical region: the view round aborts without a request.
    fixture.device.report_geometry(false);
    let before = fixture.transport.requests().len();
    assert!(
        fixture.until(|f| f.host.rounds().is_empty() && f.events(EventKind::RoundAborted).len() == 1, 30_000),
        "the next round aborts"
    );
    assert_eq!(fixture.transport.requests().len(), before, "no request is sent for an unverified view frame");
    let reason = fixture.events(EventKind::RoundAborted)[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("ViewUnavailable"), "{reason}");
    assert!(
        fixture.events(EventKind::FrameMissing).iter().any(|event| {
            event.data["feed"] == json!(VIEW_FEED_ID)
                || event.data["feed"] == json!(VIEW_FEED_ID.to_string())
        }),
        "the missing view feed is reported: {:?}",
        fixture.events(EventKind::FrameMissing)
    );
}
#[test]
fn a_configuration_version_change_after_arming_decays_the_view_and_restores_the_default_recipe() {
    let mut fixture = Fixture::new(vec![
        vec![
            call(
                "v1",
                "view",
                r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#,
            ),
            completed(),
        ],
        vec![text("version changed"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let trigger = fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 1);
    let mut next = TriggerConfig::clone(fixture.host.kernel().config(trigger).expect("configured"));
    next.view.max_ttl_ms = 4_000;
    fixture
        .host
        .kernel_mut()
        .replace_config(trigger, Arc::new(next), ConfigVersion::new(2).unwrap(), fixture.now)
        .expect("the edited configuration is installed as version 2");
    assert!(
        fixture.until(|f| f.named("view.decayed").iter().any(|event| event.data["reason"] == "configuration version changed"), 50),
        "the old-version reservation decays: {:?}",
        fixture.named("view.decayed")
    );
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    assert_default_feed(&fixture, &content);
    assert!(!suffix_text(&content).contains("view observation"));
    assert!(fixture.named("view.served").is_empty());
}
#[cfg(feature = "browser-host")]
#[test]
fn a_roi_view_at_dpr_two_keeps_physical_pixels_and_requests_the_css_capture_rect() {
    let mut fixture = Fixture::with_dpr(
        2.0,
        vec![
            vec![
                call(
                    "v1",
                    "view",
                    r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":600}}"#,
                ),
                completed(),
            ],
            vec![text("dpr2 sees the physical ROI"), completed()],
        ],
    );
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1);
    let index = content.iter().position(|part| part["image_url"].is_string()).unwrap();
    let note = note_after(&content, index);
    assert!(note.contains("mode=roi; format=raw; window=latest(count=1,max_age_ms=600)"), "note: {note}");
    assert!(note.contains("ephemeral=true"), "note: {note}");
    // The image is the physical 32x24 crop at (40,30) device pixels, not the
    // 64x48-style CSS rectangle a dpr-aware adapter was asked to capture; the
    // encoder's base annotation is in image pixels 0,0 32x24 and the decoded
    // pixel colour below identifies physical origin (40,30).
    assert!(note.contains("bbox=x=0 y=0 w=32 h=24"), "the encoder's base annotation covers the physical 32x24 ROI image: {note}");
    assert!(note.contains("planned=1; filled=1; complete=true"), "note: {note}");
    let rgb = decoded_at(&images[0], 32, 24, 1, 1);
    assert!(close(rgb[0], 160, 8) && close(rgb[1], 100, 8) && close(rgb[2], 70, 8), "physical ROI pixels at DPR 2: {rgb:?}");
    let capture = fixture
        .device
        .captures()
        .into_iter()
        .map(|(request, _)| request)
        .find(|request| request.roi == Some(Rect { x: 20, y: 15, width: 16, height: 12 }))
        .expect("the host converted the physical ROI (40,30,32,24) to the CSS rect (20,15,16,12) at DPR 2");
    assert_eq!(capture.scale, adapter::Scale::Device, "the feed still requests physical-scale capture");
}
#[cfg(feature = "browser-host")]
#[test]
fn a_roi_view_at_fractional_dpr_serves_the_frame_the_device_snapped_to_its_pixel_grid() {
    let mut fixture = Fixture::with_dpr(
        1.5,
        vec![
            vec![
                call(
                    "v1",
                    "view",
                    r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":600}}"#,
                ),
                completed(),
            ],
            vec![text("dpr1.5 sees the physical ROI"), completed()],
        ],
    );
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    let images = suffix_images(&content);
    assert_eq!(images.len(), 1, "the accepted ROI view is served even when the adapter snaps its origin by one device pixel");
    let index = content.iter().position(|part| part["image_url"].is_string()).unwrap();
    let note = note_after(&content, index);
    assert!(note.contains("mode=roi; format=raw; window=latest(count=1,max_age_ms=600)"), "note: {note}");
    assert!(note.contains("ephemeral=true"), "note: {note}");
    assert!(note.contains("bbox=x=0 y=0 w=32 h=24"), "the encoder's base annotation covers the physical 32x24 ROI image: {note}");
    assert!(note.contains("planned=1; filled=1; complete=true"), "note: {note}");
    // The faithful synthetic adapter snaps the CSS capture rect (27,20,21,16)
    // at DPR 1.5 to device origin (41,30) and a 32x24 frame: one device pixel
    // right of the requested (40,30). The host serves that frame instead of
    // aborting the round for a missing block.
    let rgb = decoded_at(&images[0], 32, 24, 1, 1);
    assert!(close(rgb[0], 163, 8) && close(rgb[1], 100, 8) && close(rgb[2], 70, 8), "snapped ROI pixels at DPR 1.5: {rgb:?}");
    let capture = fixture
        .device
        .captures()
        .into_iter()
        .map(|(request, _)| request)
        .find(|request| request.roi == Some(Rect { x: 27, y: 20, width: 21, height: 16 }))
        .expect("the host converted physical ROI (40,30,32,24) to CSS rect (27,20,21,16) at DPR 1.5");
    assert_eq!(capture.scale, adapter::Scale::Device);
    let served = fixture.named("view.served");
    assert_eq!(served.len(), 1, "{served:?}");
}
// ---------------------------------------------------------------------------
// r2 formal regressions: menu offer gate and pure-observation fuse honesty
// ---------------------------------------------------------------------------

#[test]
fn a_constructed_view_call_is_refused_when_core_tools_are_disabled() {
    let mut fixture = Fixture::new(vec![
        vec![
            call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":300}}"#),
            text("no tool offered"),
            completed(),
        ],
        vec![text("second round"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let mut config = periodic_config(due, 1_000, true);
    config.input.tools.core = false;
    config.input.tools.tail = vec!["click".to_owned()];
    fixture.register(Ring::Reactor, config);
    let first = fixture.rounds(1);
    assert!(!request_has_tool(&first[0], "view"), "view is not in the menu when core tools are off");
    assert_eq!(fixture.named("view.armed").len(), 0, "a view call that was never offered must not arm anything");
    let refused = fixture.named("intent.refused");
    let reasons = refused
        .iter()
        .filter_map(|event| event.data["reason"].as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert_eq!(refused.len(), 1, "the constructed call is refused once: {reasons}");
    assert_eq!(refused[0].data["op"], "view");
    assert!(reasons.contains("not offered") && reasons.contains("core"), "explicit offer refusal expected: {reasons}");
    let second = fixture.rounds(1);
    let content = suffix_content(&second[0]);
    assert!(!suffix_text(&content).contains("view observation"), "the unoffered call must not change the next payload");
    assert!(fixture.named("view.served").is_empty());
    assert_default_feed(&fixture, &content);
}

#[cfg(feature = "browser-host")]
#[test]
fn a_refused_management_call_does_not_reset_the_pure_view_fuse() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("v2", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![
            call("v3", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#),
            call("m1", "tg", r#"{"cmd":"list"}"#),
            completed(),
        ],
        vec![call("v4", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("after"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    fixture.rounds(1);
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 2, "rounds 1 and 2 arm; round 3 view is over the pure limit");
    let refused = fixture.named("intent.refused");
    let reasons: Vec<String> = refused.iter().map(|event| event.data["reason"].as_str().unwrap_or_default().to_owned()).collect();
    assert!(reasons.iter().any(|reason| reason.contains("pure view round limit reached")), "{reasons:?}");
    assert!(reasons.iter().any(|reason| reason.contains("the management command was refused: Denied")), "the tg list call is refused: {reasons:?}");
    // Round 4: the refused management call is not an action; the third pure
    // view round must still have extended the fuse, so v4 is refused too.
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 2, "a refused management call must not reset the pure-view fuse");
    let refused_after_four = fixture.named("intent.refused");
    let last_reason = refused_after_four.last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(last_reason.contains("pure view round limit reached"), "round 4 view is still refused: {last_reason}");
}

#[cfg(feature = "browser-host")]
#[test]
fn a_plain_text_round_does_not_reset_the_pure_view_fuse() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("v2", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("just thinking out loud"), completed()],
        vec![call("v4", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("after"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    fixture.rounds(1);
    fixture.rounds(1);
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 2, "plain text is not an action; it must not reset the pure-view fuse");
    let last_reason = fixture
        .named("intent.refused")
        .last()
        .and_then(|event| event.data["reason"].as_str().map(str::to_owned))
        .unwrap_or_default();
    assert!(last_reason.contains("pure view round limit reached"), "round 4 view stays refused after a text-only round: {last_reason}");
}

#[cfg(feature = "browser-host")]
#[test]
fn a_refused_action_does_not_reset_the_pure_view_fuse() {
    let mut fixture = Fixture::new(vec![
        vec![call("v1", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![call("v2", "view", r#"{"mode":"roi","roi":{"x":40,"y":30,"w":32,"h":24},"window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![
            call("c3", "click", r#"{"x":5,"y":5}"#),
            call("v3", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#),
            completed(),
        ],
        vec![call("v4", "view", r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#), completed()],
        vec![text("after"), completed()],
    ]);
    let due = first_due_ms(&fixture);
    let mut config = periodic_config(due, 1_000, true);
    // click is offered but not allowed by the output boundary: the effect is refused.
    config.output.actions = vec!["press".to_owned()];
    fixture.register(Ring::Reactor, config);
    fixture.rounds(1);
    fixture.rounds(1);
    fixture.rounds(1);
    let reasons_after_three: Vec<String> = fixture.named("intent.refused").iter().map(|event| event.data["reason"].as_str().unwrap_or_default().to_owned()).collect();
    assert!(reasons_after_three.iter().any(|reason| reason.contains("the action is not allowed in this round")), "the click is refused before the kernel: {reasons_after_three:?}");
    assert_eq!(fixture.named("view.armed").len(), 2);
    fixture.rounds(1);
    assert_eq!(fixture.named("view.armed").len(), 2, "a refused action must not reset the pure-view fuse");
    let last_reason = fixture.named("intent.refused").last().and_then(|event| event.data["reason"].as_str().map(str::to_owned)).unwrap_or_default();
    assert!(last_reason.contains("pure view round limit reached"), "round 4 view stays refused after a refused action: {last_reason}");
}
#[test]
fn view_field_defaults_and_bounds_round_trip_through_the_config_contract() {
    let config = TriggerConfig::default();
    assert!(!config.view.enabled);
    assert_eq!(config.view.modes.len(), 0);
    assert_eq!(config.view.max_fps, 30.0);
    assert_eq!(config.view.max_window_ms, 2_000);
    assert_eq!(config.view.max_ttl_ms, 5_000);
    assert_eq!(config.view.max_ttl_turns, 2);
    assert_eq!(config.view.max_pure_rounds, 2);
    let value = config.to_value();
    assert_eq!(value["view"]["enabled"], false);
    let round_trip = TriggerConfig::from_value(&value).expect("the view section round-trips");
    assert_eq!(round_trip, config);
    let mut bad = config.clone();
    bad.view.max_fps = 0.0;
    bad.view.max_window_ms = 0;
    bad.view.max_ttl_ms = 0;
    bad.view.max_ttl_turns = 0;
    bad.view.max_pure_rounds = 0;
    bad.view.modes = vec!["wide".to_owned(), "zoom".to_owned(), "wide".to_owned()];
    let violations = hyperreactor_kernel::contract::validate::validate(&bad).unwrap_err();
    let paths: Vec<_> = violations.iter().map(|v| v.path.as_str()).collect();
    for wanted in ["view.max_fps", "view.max_window_ms", "view.max_ttl_ms", "view.max_ttl_turns", "view.max_pure_rounds", "view.modes[1]", "view.modes[2]"] {
        assert!(paths.contains(&wanted), "missing violation {wanted}: {paths:?}");
    }
    let mut reserved = config.clone();
    reserved.view.enabled = true;
    reserved.capture.feeds = vec![FeedSpec { id: VIEW_FEED_ID, ..Default::default() }];
    let feed_window = FeedWindow { latest: Some(LatestWindow::default()), ..Default::default() };
    reserved.capture.feeds[0].window = feed_window;
    let violations = hyperreactor_kernel::contract::validate::validate(&reserved).unwrap_err();
    assert!(violations.iter().any(|v| v.rule == "capture.feeds.id.reserved"));
    // With active-view control disabled the whole pre-existing feed id space
    // stays available: the reservation only exists while view.enabled is true.
    reserved.view.enabled = false;
    let otherwise = hyperreactor_kernel::contract::validate::validate(&reserved).err().unwrap_or_default();
    assert!(
        !otherwise.iter().any(|v| v.rule == "capture.feeds.id.reserved"),
        "the reserved id is free when view is disabled: {otherwise:?}"
    );
    // F4: 0xFFFFFFFE maps to the same internal id as 0x7FFFFFFE after the
    // CAPTURE_FEED_ID_OFFSET is applied. That alias is rejected in EVERY view
    // configuration, enabled or disabled, matching the runtime binding check.
    for enabled in [true, false] {
        let mut alias = config.clone();
        alias.view.enabled = enabled;
        alias.capture.feeds = vec![FeedSpec {
            id: 0xFFFF_FFFE,
            window: FeedWindow { latest: Some(LatestWindow::default()), ..Default::default() },
            ..Default::default()
        }];
        let violations = hyperreactor_kernel::contract::validate::validate(&alias).unwrap_err();
        assert!(
            violations.iter().any(|v| v.rule == "capture.feeds.id.alias"),
            "the high-bit alias is rejected even with view.enabled={enabled}: {violations:?}"
        );
        assert!(
            !violations.iter().any(|v| v.rule == "capture.feeds.id.reserved"),
            "the alias has its own reason, not the exact-id one: {violations:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Documented ACTIVE-VISION.md numeric bounds and per-round call limit.
// ---------------------------------------------------------------------------
#[test]
fn view_request_parser_pins_documented_geometry_window_fps_and_ttl_boundaries() {
    use hyperreactor_kernel::contract::config::{
        Roi as ConfigRoi, VIEW_MAX_FPS_LIMIT, VIEW_MAX_PURE_ROUNDS_LIMIT, VIEW_MAX_TTL_MS_LIMIT,
        VIEW_MAX_TTL_TURNS_LIMIT, VIEW_MAX_WINDOW_MS_LIMIT,
    };
    use hyperreactor_kernel::host::view::{
        MAX_VIEW_CALLS_PER_ROUND, MAX_VIEW_FRAMES, MAX_VIEW_ROI_SIDE, ViewMode, parse_view_request,
    };
    use hyperreactor_kernel::roi::Roi;

    assert_eq!(MAX_VIEW_CALLS_PER_ROUND, 4);
    assert_eq!(MAX_VIEW_ROI_SIDE, 8192);
    assert_eq!(MAX_VIEW_FRAMES, 64);
    assert_eq!(VIEW_MAX_FPS_LIMIT, 120.0);
    assert_eq!(VIEW_MAX_WINDOW_MS_LIMIT, 10_000);
    assert_eq!(VIEW_MAX_TTL_MS_LIMIT, 60_000);
    assert_eq!(VIEW_MAX_TTL_TURNS_LIMIT, 8);
    assert_eq!(VIEW_MAX_PURE_ROUNDS_LIMIT, 8);

    let mut config = TriggerConfig::default();
    config.view.enabled = true;
    let parse = |config: &TriggerConfig, viewport: Option<Roi>, raw: Value| {
        parse_view_request(&raw, config, viewport, 80)
    };
    let large = Some(Roi::new(0, 0, 10_000, 10_000).unwrap());

    let latest = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"latest","count":8,"max_age_ms":2000}}),
    )
    .expect("latest count=8 and max_age_ms=2000 are inclusive");
    assert_eq!(latest.mode, ViewMode::Wide);
    assert_eq!(latest.ttl_ms, 5000, "default ttl_ms is view.max_ttl_ms");
    assert_eq!(latest.ttl_turns, 1, "default ttl_turns is one round");
    assert_eq!(
        latest.feed.window.latest,
        Some(LatestWindow {
            count: 8,
            max_age_ms: 2000,
        })
    );
    assert_eq!(latest.feed.max_frames, 64);
    assert_eq!(latest.format(), "raw");

    for (raw, needle) in [
        (
            json!({"mode":"wide","window":{"kind":"latest","count":0,"max_age_ms":200}}),
            "window.count must be between 1 and 8",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":9,"max_age_ms":200}}),
            "window.count must be between 1 and 8",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":0}}),
            "window.max_age_ms must be between 1 and 2000",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":2001}}),
            "window.max_age_ms must be between 1 and 2000",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":200,"fps":10}}),
            "window.fps is not valid for a `latest` window",
        ),
    ] {
        let error = parse(&config, large, raw.clone()).expect_err("must be refused");
        assert!(error.contains(needle), "{raw}: {error}");
    }

    let roi = parse(
        &config,
        large,
        json!({"mode":"roi","roi":{"x":0,"y":0,"w":8192,"h":8192},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
    )
    .expect("ROI side 8192 is inclusive");
    assert_eq!(
        roi.feed.roi,
        Some(ConfigRoi {
            x: 0,
            y: 0,
            w: 8192,
            h: 8192,
        })
    );
    let small = Some(Roi::new(0, 0, 160, 120).unwrap());
    for (viewport, raw, needle) in [
        (
            large,
            json!({"mode":"roi","roi":{"x":0,"y":0,"w":8193,"h":1},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "roi.w and roi.h must be between 1 and 8192",
        ),
        (
            large,
            json!({"mode":"roi","roi":{"x":0,"y":0,"w":1,"h":0},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "roi.w and roi.h must be between 1 and 8192",
        ),
        (
            large,
            json!({"mode":"roi","roi":{"x":-1,"y":0,"w":1,"h":1},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "roi.x and roi.y must not be negative",
        ),
        (
            large,
            json!({"mode":"roi","roi":{"x":0,"y":0,"w":1,"h":1,"z":0},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "unknown roi field `z`",
        ),
        (
            None,
            json!({"mode":"roi","roi":{"x":0,"y":0,"w":1,"h":1},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "the scene viewport has not been observed yet; roi cannot be bounded",
        ),
        (
            small,
            json!({"mode":"roi","roi":{"x":100,"y":0,"w":61,"h":1},"window":{"kind":"latest","count":1,"max_age_ms":200}}),
            "outside the observed physical viewport 160x120",
        ),
    ] {
        let error = parse(&config, viewport, raw.clone()).expect_err("must be refused");
        assert!(error.contains(needle), "{raw}: {error}");
    }

    let at = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"at","at_ms":-2000}}),
    )
    .expect("at_ms -2000 is inclusive");
    assert_eq!(at.feed.window.at_ms, Some(-2000));
    let at_now = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"at","at_ms":0}}),
    )
    .expect("at_ms 0 is inclusive");
    assert_eq!(at_now.feed.window.at_ms, Some(0));
    for at_ms in [1, -2001] {
        let error = parse(
            &config,
            large,
            json!({"mode":"wide","window":{"kind":"at","at_ms":at_ms}}),
        )
        .unwrap_err();
        assert!(
            error.contains(
                "window.at_ms must be an offset in [-2000, 0] ms from the next round anchor"
            ),
            "{at_ms}: {error}"
        );
    }

    let slow = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-1000,0],"fps":0.1}}),
    )
    .expect("0.1 fps is inclusive");
    assert_eq!(slow.feed.window.fps, Some(0.1));
    let fast = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-2000,0],"fps":30}}),
    )
    .expect("30 fps and the 2000 ms span are inclusive");
    assert_eq!(fast.feed.window.range_ms, Some([-2000, 0]));
    assert_eq!(fast.feed.window.fps, Some(30.0));
    for (raw, needle) in [
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[-1000,0],"fps":0.09}}),
            "window.fps must be between 0.1 and 30 (view.max_fps)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[-1000,0],"fps":30.01}}),
            "window.fps must be between 0.1 and 30 (view.max_fps)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[-100,-100],"fps":10}}),
            "window.range_ms needs a < b",
        ),
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[0,100],"fps":10}}),
            "window.range_ms must end at or before the next round anchor and span at most 2000 ms",
        ),
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[-2001,0],"fps":10}}),
            "window.range_ms must end at or before the next round anchor and span at most 2000 ms",
        ),
        (
            json!({"mode":"wide","window":{"kind":"range","range_ms":[-100],"fps":10}}),
            "window.range_ms must be a two-integer array [a, b]",
        ),
    ] {
        let error = parse(&config, large, raw.clone()).expect_err("must be refused");
        assert!(error.contains(needle), "{raw}: {error}");
    }

    let flow = parse(
        &config,
        large,
        json!({"mode":"flow","window":{"kind":"range","range_ms":[-50,0],"fps":10}}),
    )
    .unwrap_err();
    assert!(
        flow.contains(
            "mode `flow` (flow) needs at least 2 frames in its window; the window yields 1"
        ),
        "{flow}"
    );
    let rgb = parse(
        &config,
        large,
        json!({"mode":"burst_rgb","window":{"kind":"range","range_ms":[-150,0],"fps":10}}),
    )
    .unwrap_err();
    assert!(
        rgb.contains(
            "mode `burst_rgb` (rgb) needs at least 3 frames in its window; the window yields 2"
        ),
        "{rgb}"
    );

    let preroll = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"preroll","preroll_ms":2000,"fps":10}}),
    )
    .expect("preroll_ms 2000 is inclusive");
    assert_eq!(preroll.feed.window.preroll_ms, Some(2000));
    for (raw, needle) in [
        (
            json!({"mode":"wide","window":{"kind":"preroll","preroll_ms":0,"fps":10}}),
            "window.preroll_ms must be between 1 and 2000 (view.max_window_ms)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"preroll","preroll_ms":2001,"fps":10}}),
            "window.preroll_ms must be between 1 and 2000 (view.max_window_ms)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"preroll","preroll_ms":100}}),
            "window.fps is required for range and preroll windows",
        ),
    ] {
        let error = parse(&config, large, raw.clone()).expect_err("must be refused");
        assert!(error.contains(needle), "{raw}: {error}");
    }

    let mut wide_policy = config.clone();
    wide_policy.view.max_window_ms = VIEW_MAX_WINDOW_MS_LIMIT;
    wide_policy.view.max_fps = VIEW_MAX_FPS_LIMIT;
    let sixty_four = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-3938,0],"fps":16}}),
    )
    .expect("64 planned frames are inclusive");
    assert_eq!(sixty_four.feed.window.range_ms, Some([-3938, 0]));
    let over_frames = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-4000,0],"fps":16}}),
    )
    .unwrap_err();
    assert_eq!(
        over_frames,
        "the window asks for 65 frames; at most 64 are allowed for one view"
    );
    let max_fps = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-500,0],"fps":120}}),
    )
    .expect("120 fps is inclusive");
    assert_eq!(max_fps.feed.window.fps, Some(120.0));
    let over_fps = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"range","range_ms":[-500,0],"fps":120.001}}),
    )
    .unwrap_err();
    assert!(
        over_fps.contains("window.fps must be between 0.1 and 120 (view.max_fps)"),
        "{over_fps}"
    );
    let max_window = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":10000}}),
    )
    .expect("max_age_ms 10000 is inclusive");
    assert_eq!(
        max_window.feed.window.latest,
        Some(LatestWindow {
            count: 1,
            max_age_ms: 10_000,
        })
    );
    let over_window = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":10001}}),
    )
    .unwrap_err();
    assert!(
        over_window.contains("window.max_age_ms must be between 1 and 10000 (view.max_window_ms)"),
        "{over_window}"
    );
    let max_preroll = parse(
        &wide_policy,
        large,
        json!({"mode":"wide","window":{"kind":"preroll","preroll_ms":10000,"fps":0.1}}),
    )
    .expect("preroll_ms 10000 is inclusive");
    assert_eq!(max_preroll.feed.window.preroll_ms, Some(10_000));

    let ttl = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_ms":1,"ttl_turns":2}),
    )
    .expect("ttl_ms 1 and ttl_turns 2 are inclusive");
    assert_eq!((ttl.ttl_ms, ttl.ttl_turns), (1, 2));
    let ttl_max = parse(
        &config,
        large,
        json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_ms":5000}),
    )
    .expect("ttl_ms 5000 is inclusive");
    assert_eq!((ttl_max.ttl_ms, ttl_max.ttl_turns), (5000, 1));
    for (raw, needle) in [
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_ms":0}),
            "ttl_ms must be between 1 and 5000 (view.max_ttl_ms)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_ms":5001}),
            "ttl_ms must be between 1 and 5000 (view.max_ttl_ms)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_turns":0}),
            "ttl_turns must be between 1 and 2 (view.max_ttl_turns)",
        ),
        (
            json!({"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500},"ttl_turns":3}),
            "ttl_turns must be between 1 and 2 (view.max_ttl_turns)",
        ),
    ] {
        let error = parse(&config, large, raw.clone()).expect_err("must be refused");
        assert!(error.contains(needle), "{raw}: {error}");
    }

    let mut bounds = TriggerConfig::default();
    bounds.view.modes = vec![
        "wide".to_owned(),
        "roi".to_owned(),
        "flow".to_owned(),
        "burst_rgb".to_owned(),
        "burst_grid".to_owned(),
    ];
    bounds.view.max_fps = VIEW_MAX_FPS_LIMIT;
    bounds.view.max_window_ms = VIEW_MAX_WINDOW_MS_LIMIT;
    bounds.view.max_ttl_ms = VIEW_MAX_TTL_MS_LIMIT;
    bounds.view.max_ttl_turns = VIEW_MAX_TTL_TURNS_LIMIT;
    bounds.view.max_pure_rounds = VIEW_MAX_PURE_ROUNDS_LIMIT;
    let violations = hyperreactor_kernel::contract::validate::validate(&bounds)
        .err()
        .unwrap_or_default();
    assert!(
        !violations.iter().any(|v| v.path.starts_with("view.")),
        "documented view maximums validate: {violations:?}"
    );
}

#[test]
fn a_round_refuses_a_fifth_view_call_after_four_attempts() {
    let args = r#"{"mode":"wide","window":{"kind":"latest","count":1,"max_age_ms":500}}"#;
    let mut steps = Vec::new();
    for index in 0..5 {
        steps.push(call(&format!("v{index}"), "view", args));
    }
    steps.push(text("done"));
    steps.push(completed());
    let mut fixture = Fixture::new(vec![steps]);
    let due = first_due_ms(&fixture);
    fixture.register(Ring::Reactor, periodic_config(due, 1_000, true));
    fixture.rounds(1);
    let armed = fixture.named("view.armed");
    assert_eq!(
        armed.len(),
        4,
        "four accepted view calls arm reservations: {armed:?}"
    );
    let refused = fixture.named("intent.refused");
    assert_eq!(refused.len(), 1, "the fifth call is refused: {refused:?}");
    assert_eq!(refused[0].data["op"], json!("view"));
    assert!(
        refused[0].data["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("view call limit reached: at most 4 view calls per round"),
        "{refused:?}"
    );
}
