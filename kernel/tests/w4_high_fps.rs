//! W4.5 sustained source for the W4 media acceptance (w4-media).
//!
//! The harness is copied verbatim from `verify_video.rs` (which was copied
//! from the untracked T-VER-VIDEO verification file); the long-run test at the
//! bottom is W4.5-specific and product sources are untouched.

#![allow(dead_code)]

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, ActReply, ActStatus, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage,
        DeviceRequest, Failure, Frame, ImageGeometry, Rect, Response, ResponseBody, Scale, Ticket,
    },
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, Detail, FeedSpec as ContractFeed,
            FeedWindow, Protocol, RenewMode,
            Roi as ConfigRoi, RpmClass, SourceKind, TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        preroll::{BlockRequest, PreparedBlock},
        program::ProgramRegistry,
        testing::{RecordingOutput, scene},
    },
    media::{
        codec,
        frame::StoredFrame,
    },
    obs::{EventKind, ObsEvent},
    roi::Roi,
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Duration,
};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const STEP_US: u64 = 1_000;
const VIEW_W: u32 = 64;
const VIEW_H: u32 = 48;

// ---------------------------------------------------------------------------
// Synthetic device
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum GeometryMode {
    /// Report what the adapter contract says for the request, like
    /// `browser/adapter.mjs`: the requested rectangle and its scale decide the
    /// image size, origin and region.
    Faithful,
    /// Report one fixed geometry for every capture.
    Fixed {
        origin_dev: (i32, i32),
        scale: Scale,
        dpr: f64,
        viewport: (u32, u32),
        size: (u32, u32),
    },
    /// Report no geometry at all.
    None,
}

#[derive(Debug, Clone)]
struct DevPlan {
    geometry: GeometryMode,
    /// Explicit `started_us` per capture request, in request order; missing
    /// entries report the host instant at which the request was sent.
    started: Vec<u64>,
    /// Capture request indices (1-based) whose replies are held until the test
    /// releases them.
    held_captures: Vec<usize>,
    /// Capture request indices answered with `ResponseBody::Failed`.
    failed_captures: Vec<usize>,
    /// Capture request indices that are never answered.
    dropped_captures: Vec<usize>,
}

impl Default for DevPlan {
    fn default() -> Self {
        Self {
            geometry: GeometryMode::Faithful,
            started: Vec::new(),
            held_captures: Vec::new(),
            failed_captures: Vec::new(),
            dropped_captures: Vec::new(),
        }
    }
}

struct DevState {
    plan: DevPlan,
    scene: adapter::SceneInfo,
    caps: Caps,
    next_ticket: u64,
    requests: Vec<(Ticket, DeviceRequest, u64)>,
    messages: VecDeque<DeviceMessage>,
    held: Vec<(usize, DeviceMessage)>,
    release_held: bool,
    captures: usize,
    estops: Vec<String>,
}

/// A recording device whose capture replies are scripted: geometry mode,
/// sampling instants and failures are chosen by the test.
struct Dev {
    state: Mutex<DevState>,
}

impl Dev {
    fn new(scene: adapter::SceneInfo, plan: DevPlan) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DevState {
                plan,
                scene,
                caps: Caps {
                    device: "synthetic".to_owned(),
                    version: "1".to_owned(),
                    ops: Vec::new(),
                    formats: vec!["raw".to_owned()],
                    scales: vec!["device".to_owned(), "css".to_owned()],
                    events: Vec::new(),
                    raw: Value::Null,
                },
                next_ticket: 0,
                requests: Vec::new(),
                messages: VecDeque::new(),
                held: Vec::new(),
                release_held: false,
                captures: 0,
                estops: Vec::new(),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DevState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn requests(&self) -> Vec<(Ticket, DeviceRequest, u64)> {
        self.lock().requests.clone()
    }

    fn capture_requests(&self) -> Vec<CaptureRequest> {
        self.lock()
            .requests
            .iter()
            .filter_map(|(_, request, _)| match request {
                DeviceRequest::Capture(capture) => Some(capture.clone()),
                _ => None,
            })
            .collect()
    }

    fn captures(&self) -> usize {
        self.lock().captures
    }

    fn estops(&self) -> Vec<String> {
        self.lock().estops.clone()
    }

    fn release_held(&self) {
        self.lock().release_held = true;
    }

    fn push(&self, message: DeviceMessage) {
        self.lock().messages.push_back(message);
    }
}

fn synthetic_pixels(width: u32, height: u32, sequence: u64, captured_us: u64) -> Vec<u8> {
    let mut out = vec![0u8; width as usize * height as usize * 4];
    let span = width.saturating_sub(16).max(1);
    let origin_x = 2 + ((sequence as u32).saturating_sub(1).wrapping_mul(4)) % span;
    let block_h = height.min(16);
    let origin_y = height.saturating_sub(block_h) / 2;
    for y in 0..height {
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            let inside =
                x >= origin_x && x < origin_x + 16 && y >= origin_y && y < origin_y + block_h;
            let (r, g, b) = if inside {
                (
                    (160 + (x * 7 + y * 3) % 80) as u8,
                    (140 + (x * 5 + y * 11) % 80) as u8,
                    60,
                )
            } else {
                (24, 28, 36)
            };
            out[i] = r;
            out[i + 1] = g;
            out[i + 2] = b;
            out[i + 3] = 255;
        }
    }
    if out.len() >= 16 {
        out[..8].copy_from_slice(&sequence.to_le_bytes());
        out[8..16].copy_from_slice(&captured_us.to_le_bytes());
    }
    out
}

fn faithful_geometry(
    scene: &adapter::SceneInfo,
    request: &CaptureRequest,
) -> ((u32, u32), Option<ImageGeometry>) {
    let viewport = (scene.viewport.w, scene.viewport.h);
    let dpr = scene.viewport.dpr;
    let clip = request.roi.unwrap_or(Rect {
        x: 0,
        y: 0,
        width: viewport.0,
        height: viewport.1,
    });
    let k = match request.scale {
        Scale::Device => dpr,
        Scale::Css => 1.0,
    };
    let half_up = |value: f64| (value + 0.5).floor();
    let origin = (
        half_up(f64::from(clip.x) * k) as i32,
        half_up(f64::from(clip.y) * k) as i32,
    );
    let mut css_width = clip.width;
    let mut css_height = clip.height;
    if k != 1.0 {
        let far_x = (f64::from(clip.x) + f64::from(clip.width)) * k;
        let far_y = (f64::from(clip.y) + f64::from(clip.height)) * k;
        let right = f64::from(clip.x) + f64::from(clip.width);
        let bottom = f64::from(clip.y) + f64::from(clip.height);
        if right < f64::from(viewport.0)
            && f64::from(origin.0) + half_up(f64::from(css_width) * k) < (far_x - 0.5).ceil()
        {
            css_width += 1;
        }
        if bottom < f64::from(viewport.1)
            && f64::from(origin.1) + half_up(f64::from(css_height) * k) < (far_y - 0.5).ceil()
        {
            css_height += 1;
        }
    }
    let size = (
        half_up(f64::from(css_width) * k) as u32,
        half_up(f64::from(css_height) * k) as u32,
    );
    let geometry = ImageGeometry::new(
        clip,
        origin.0,
        origin.1,
        request.scale,
        dpr,
        size.0,
        size.1,
        viewport.0,
        viewport.1,
    )
    .ok();
    (size, geometry)
}

fn build_capture(
    mode: &GeometryMode,
    request: &CaptureRequest,
    scene: &adapter::SceneInfo,
    sequence: usize,
    started_us: u64,
) -> (Frame, Option<ImageGeometry>, u64) {
    let (size, geometry) = match mode {
        GeometryMode::Faithful => faithful_geometry(scene, request),
        GeometryMode::Fixed {
            origin_dev,
            scale,
            dpr,
            viewport,
            size,
        } => {
            let geometry = ImageGeometry::new(
                request.roi.unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width: viewport.0,
                    height: viewport.1,
                }),
                origin_dev.0,
                origin_dev.1,
                *scale,
                *dpr,
                size.0,
                size.1,
                viewport.0,
                viewport.1,
            )
            .ok();
            (*size, geometry)
        }
        GeometryMode::None => ((scene.viewport.w, scene.viewport.h), None),
    };
    let frame = Frame {
        w: size.0,
        h: size.1,
        format: "raw".to_owned(),
        bytes: synthetic_pixels(size.0, size.1, sequence as u64 + 1, started_us),
    };
    (frame, geometry, started_us)
}

impl Device for Dev {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let mut state = self.lock();
        state.next_ticket += 1;
        let ticket = Ticket::new(state.next_ticket);
        state.requests.push((ticket, request.clone(), now_us));
        match request {
            DeviceRequest::Scene => {
                let body = ResponseBody::Scene(state.scene.clone());
                state.messages.push_back(DeviceMessage::Response(Response {
                    ticket,
                    sent_us: now_us,
                    body,
                }));
            }
            DeviceRequest::Capture(request) => {
                state.captures += 1;
                let index = state.captures;
                if state.plan.dropped_captures.contains(&index) {
                    return ticket;
                }
                let body = if state.plan.failed_captures.contains(&index) {
                    ResponseBody::Failed(Failure {
                        code: "capture_failed".to_owned(),
                        message: "the scripted capture failed".to_owned(),
                    })
                } else {
                    let started = state
                        .plan
                        .started
                        .get(index - 1)
                        .copied()
                        .unwrap_or(now_us);
                    let scene = state.scene.clone();
                    let (frame, geometry, started) = build_capture(
                        &state.plan.geometry,
                        &request,
                        &scene,
                        index,
                        started,
                    );
                    ResponseBody::Capture(CaptureReply {
                        frame,
                        geometry,
                        started_us: started,
                        finished_us: started,
                    })
                };
                let message = DeviceMessage::Response(Response {
                    ticket,
                    sent_us: now_us,
                    body,
                });
                if state.plan.held_captures.contains(&index) {
                    state.held.push((index, message));
                } else {
                    state.messages.push_back(message);
                }
            }
            DeviceRequest::Candidates { .. } => {
                state
                    .messages
                    .push_back(DeviceMessage::Response(Response {
                        ticket,
                        sent_us: now_us,
                        body: ResponseBody::Candidates(hyperreactor_kernel::adapter::CandidateReply::unversioned(Vec::new())),
                    }));
            }
            DeviceRequest::Eval { .. } => {
                state
                    .messages
                    .push_back(DeviceMessage::Response(Response {
                        ticket,
                        sent_us: now_us,
                        body: ResponseBody::Eval(Value::Null),
                    }));
            }
            DeviceRequest::Release(_) => {
                state
                    .messages
                    .push_back(DeviceMessage::Response(Response {
                        ticket,
                        sent_us: now_us,
                        body: ResponseBody::Release(Vec::new()),
                    }));
            }
            DeviceRequest::Act(_) => {
                state
                    .messages
                    .push_back(DeviceMessage::Response(Response {
                        ticket,
                        sent_us: now_us,
                        body: ResponseBody::Act(ActReply {
                            status: ActStatus::Applied,
                            detail: String::new(),
                            code: None,
                            started_us: now_us,
                            finished_us: now_us,
                        }),
                    }));
            }
        }
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut state = self.lock();
        if state.release_held {
            state.release_held = false;
            let held = std::mem::take(&mut state.held);
            for (_, message) in held {
                state.messages.push_back(message);
            }
        }
        state.messages.drain(..).collect()
    }

    fn cancel(&self, _tickets: &[Ticket]) {}

    fn estop(&self, reason: &str) {
        self.lock().estops.push(reason.to_owned());
    }

    fn caps(&self) -> Caps {
        self.lock().caps.clone()
    }
}

// ---------------------------------------------------------------------------
// Host fixture
// ---------------------------------------------------------------------------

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

fn scene_with(width: u32, height: u32, dpr: f64) -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport {
        w: width,
        h: height,
        dpr,
    };
    info
}

fn small_scene() -> adapter::SceneInfo {
    scene_with(VIEW_W, VIEW_H, 1.0)
}

struct Fixture {
    host: Host,
    dev: Arc<Dev>,
    clock: Arc<ManualClock>,
    transport: ScriptedTransport,
    log: Arc<Mutex<Vec<ProgProbe>>>,
}

impl Fixture {
    fn new(plan: DevPlan) -> Self {
        Self::build(small_scene(), plan, None, |_| {})
    }

    fn with_tune(plan: DevPlan, tune: impl FnOnce(&mut HostConfig)) -> Self {
        Self::build(small_scene(), plan, None, tune)
    }

    fn with_scene(scene: adapter::SceneInfo, plan: DevPlan) -> Self {
        Self::build(scene, plan, None, |_| {})
    }

    fn with_scene_tune(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build(scene, plan, None, tune)
    }

    fn with_programs(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        registry: ProgramRegistry,
        log: Arc<Mutex<Vec<ProgProbe>>>,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build_with(scene, plan, Some(registry), log, tune)
    }

    fn build(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        registry: Option<ProgramRegistry>,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build_with(scene, plan, registry, Arc::new(Mutex::new(Vec::new())), tune)
    }

    fn build_with(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        registry: Option<ProgramRegistry>,
        log: Arc<Mutex<Vec<ProgProbe>>>,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        let dev = Dev::new(scene, plan);
        let transport = ScriptedTransport::repeating(vec![Step::Event(
            TransportEvent::Completed { usage: None },
        )]);
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        config.device.wake_poll_us = 50;
        config.device.idle_poll_us = 200;
        config.security.policy = open_policy();
        tune(&mut config);
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(dev.clone());
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        deps.output = Arc::new(RecordingOutput::new());
        if let Some(registry) = registry {
            deps.programs = registry;
        }
        let host = Host::new(config, deps);
        let mut fixture = Self {
            host,
            dev,
            clock,
            transport,
            log,
        };
        fixture.wait_scene();
        fixture
    }

    fn wait_scene(&mut self) {
        for _ in 0..2_000 {
            if self.host.scene().observed {
                return;
            }
            self.host.step(NOW);
            thread::sleep(Duration::from_millis(1));
        }
        panic!("the host did not observe the scene");
    }

    /// Advance the injected clock by 1 ms and step the host once, giving the
    /// device pump thread a moment to deliver what the device produced.
    fn step(&mut self) {
        let now = self.clock.advance(STEP_US);
        self.host.step(now);
        thread::sleep(Duration::from_micros(300));
    }

    /// Advance the injected clock by an explicit amount and step the host once.
    fn step_by(&mut self, us: u64) {
        let now = self.clock.advance(us);
        self.host.step(now);
        thread::sleep(Duration::from_micros(300));
    }

    /// Let asynchronously arriving capture replies and encoder results land
    /// without advancing the injected clock: host steps at the same instant
    /// until the prepared block for `deadline_us` exists or the real-time
    /// budget (one second) is spent.
    fn wait_encoded_until(&mut self, deadline_us: u64) {
        for _ in 0..2000 {
            if self
                .host
                .preroll()
                .prepared()
                .iter()
                .any(|block| block.deadline_us == deadline_us)
            {
                return;
            }
            thread::sleep(Duration::from_micros(200));
            let now = self.clock.now();
            self.host.step(now);
        }
    }

    fn step_until(&mut self, until_us: u64) {
        while self.clock.now() < until_us {
            self.step();
        }
    }

    /// Step until `done` holds or `limit_ms` of injected time passed.
    fn run_until(&mut self, limit_ms: u64, done: impl Fn(&Self) -> bool) -> bool {
        let until = self.clock.now().saturating_add(limit_ms * MS);
        loop {
            if done(self) {
                return true;
            }
            if self.clock.now() >= until {
                return done(self);
            }
            self.step();
        }
    }

    /// Step until no model round, program round or queued work is in flight.
    fn settle(&mut self, limit_ms: u64) -> bool {
        self.run_until(limit_ms, |f| {
            f.host.rounds().is_empty()
                && f.host.llm_rounds().is_empty()
                && !f.host.programs_busy()
        })
    }

    /// Step up to `at_us` and then until no round is in flight.
    fn settle_at(&mut self, at_us: u64, limit_ms: u64) -> bool {
        if self.clock.now() < at_us {
            self.step_until(at_us);
        }
        self.settle(limit_ms)
    }

    /// Step up to a deadline and then until no round is in flight. Unlike
    /// `settle`, this does not return before the deadline just because nothing
    /// is in flight yet.
    fn fire_round(&mut self, deadline_us: u64, limit_ms: u64) -> bool {
        if self.clock.now() < deadline_us {
            self.step_until(deadline_us);
        }
        self.settle(limit_ms)
    }

    fn wait_block(&mut self, deadline_us: u64, limit_ms: u64) -> Option<PreparedBlock> {
        let until = deadline_us.saturating_add(limit_ms * MS);
        loop {
            if let Some(block) = self
                .host
                .preroll()
                .prepared()
                .iter()
                .find(|block| block.deadline_us == deadline_us)
            {
                return Some(block.clone());
            }
            if self.clock.now() >= until {
                return None;
            }
            self.step();
        }
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn take(&mut self, request: &BlockRequest) -> Option<PreparedBlock> {
        let mut preroll = std::mem::take(self.host.preroll_mut());
        let bus = self.host.bus().clone();
        let taken = preroll.take(self.host.kernel(), request, self.clock.now(), &bus);
        *self.host.preroll_mut() = preroll;
        taken
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
            .expect("the Trigger registers")
    }
}

// ---------------------------------------------------------------------------
// Request and event helpers
// ---------------------------------------------------------------------------

fn last_user_content(request: &ModelRequest) -> Vec<Value> {
    request
        .input
        .iter()
        .rev()
        .find(|item| item["role"] == "user" && item["content"].is_array())
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default()
}

fn content_images(request: &ModelRequest) -> Vec<String> {
    last_user_content(request)
        .iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

fn content_texts(request: &ModelRequest) -> Vec<String> {
    last_user_content(request)
        .iter()
        .filter(|part| part["type"] == "input_text")
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

fn expected_url(pixels: &[u8], width: u32, height: u32, quality: u8) -> String {
    let jpeg = codec::encode_jpeg(pixels, width, height, quality).expect("a valid frame encodes");
    format!(
        "data:image/jpeg;base64,{}",
        adapter::base64_encode(&jpeg)
    )
}

fn block_urls(block: &PreparedBlock, quality: u8) -> Vec<String> {
    block
        .images
        .iter()
        .map(|image| expected_url(&image.pixels, image.width, image.height, quality))
        .collect()
}

fn event_json(events: &[ObsEvent]) -> Vec<String> {
    events.iter().map(|event| event.data.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Trigger and feed builders
// ---------------------------------------------------------------------------

fn preroll_window(preroll_ms: u64, fps: f64) -> FeedWindow {
    FeedWindow {
        preroll_ms: Some(preroll_ms),
        fps: Some(fps),
        ..FeedWindow::default()
    }
}

fn feed_cfg(id: u32, window: FeedWindow, formats: &[&str]) -> ContractFeed {
    ContractFeed {
        id,
        window,
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..ContractFeed::default()
    }
}

fn feed_with_roi(
    id: u32,
    roi: (i32, i32, u32, u32),
    window: FeedWindow,
    formats: &[&str],
) -> ContractFeed {
    let mut feed = feed_cfg(id, window, formats);
    feed.roi = Some(ConfigRoi {
        x: roi.0,
        y: roi.1,
        w: roi.2,
        h: roi.3,
    });
    feed
}

fn model_trigger_cfg(first_ms: u64, period_ms: Option<u64>, feeds: Vec<ContractFeed>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    match period_ms {
        Some(period_ms) => {
            config.source.kind = SourceKind::Periodic;
            config.source.first_ms = Some(first_ms);
            config.source.period_ms = Some(period_ms);
            config.limits.budget.rpm_class = RpmClass::Reserved;
        }
        None => {
            config.source.kind = SourceKind::Once;
            config.source.at_ms = Some(first_ms);
        }
    }
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "describe what changed".to_owned(),
        ..BlockSpec::default()
    }];
    config.capture.feeds = feeds;
    config.schedule.max_inflight = Some(1);
    config.context.follow = false;
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

fn block_request(
    trigger: Handle,
    deadline_us: u64,
    feed_id: &str,
    geometry: Option<Roi>,
    allow_unknown_geometry: bool,
) -> BlockRequest {
    BlockRequest {
        trigger,
        version: 1,
        deadline_us,
        feed_id: feed_id.to_owned(),
        geometry,
        allow_unknown_geometry,
    }
}

fn viewport_roi() -> Roi {
    Roi::new(0, 0, VIEW_W, VIEW_H).expect("a viewport")
}

// ---- program probes (scope 7) ---------------------------------------------

#[derive(Debug, Clone)]
struct ProgProbe {
    /// `latest_frame()` as the program saw it.
    latest: Option<StoredFrame>,
    /// `frame_roi(roi)` as the program saw it.
    roi: Option<StoredFrame>,
    /// 0-based order of the program invocation.
    call: u64,
}

type ProgLog = Arc<Mutex<Vec<ProgProbe>>>;

// ---------------------------------------------------------------------------
// Scope 1: full chain and provenance
// ---------------------------------------------------------------------------


// ---------------------------------------------------------------------------
// W4.5 closure: 10 rounds per tier, deterministic and real encoder paths,
// lead 0/30/50 ms, latency measured against the effective (capped) lead.
// ---------------------------------------------------------------------------

const W45_ROUNDS: usize = 10;
const W45_FIRST_MS: u64 = 10_400;
const W45_PERIOD_MS: u64 = 400;
const W45_STEP_US: u64 = 5_000;

fn w45_step_us(fps: f64) -> u64 {
    (1_000_000.0 / fps).round() as u64
}

fn w45_effective_lead_us(lead_us: u64, fps: f64) -> u64 {
    // Product clamp (preroll.rs): a capture is never requested more than half
    // a sampling period before its instant.
    lead_us.min(w45_step_us(fps) / 2)
}

#[test]
fn w4_high_fps_10_rounds_per_tier_with_latency_and_completeness() {
    let mut total_rows = 0usize;
    let mut total_supported = 0usize;
    let mut total_degraded = 0usize;
    for (group, formats) in [("deterministic_raw", &["raw"][..]), ("real_encoder_raw_flow", &["raw", "flow"][..])] {
        for lead_us in [0u64, 30_000, 50_000] {
            for fps in [10.0f64, 20.0, 30.0, 50.0] {
                let mut fx = Fixture::with_tune(DevPlan::default(), |cfg| {
                    cfg.preroll.lead_us = lead_us;
                    // Enough slots for the single periodic trigger.
                    cfg.concurrency.slots = 8;
                });
                let feed = feed_cfg(1, preroll_window(200, fps), formats);
                let mut config = model_trigger_cfg(W45_FIRST_MS, Some(W45_PERIOD_MS), vec![feed]);
                let low = fps == 10.0;
                if low {
                    config.capture.feeds[0].detail = Detail::Low;
                }
                config.limits.max_fires = None;
                config.lifecycle.renew_mode = RenewMode::Auto;
                let _handle = fx.register(0, config);
                let due0 = W45_FIRST_MS * MS;
                let period_us = W45_PERIOD_MS * MS;
                let eff_lead = w45_effective_lead_us(lead_us, fps);
                let per_round_planned = {
                    // theoretical positions of the 200 ms window at this rate
                    let step = w45_step_us(fps);
                    let span = 200_000i64;
                    1 + (span / step as i64) as usize
                };
                let mut latencies_us: Vec<u64> = Vec::new();
                let mut next_round = 0usize;
                let wall = std::time::Instant::now();
                while next_round < W45_ROUNDS {
                    let target_due = due0 + next_round as u64 * period_us;
                    // Step of 5 ms of injected time. The capture request for
                    // the deadline frame is issued at the first grid instant t
                    // with t + eff_lead >= target_due.
                    let request_grid = if lead_us > 0 {
                        target_due - (eff_lead / W45_STEP_US) * W45_STEP_US
                    } else {
                        target_due
                    };
                    let before = fx.clock.now();
                    let after = before + W45_STEP_US;
                    fx.step_by(W45_STEP_US);
                    if lead_us > 0 && after == request_grid {
                        // The deadline frame was just requested. Keep the
                        // injected clock at this instant and poll the host
                        // until the asynchronous reply and encoder result land;
                        // then compare the wall latency with the effective lead.
                        // The block is in time only if it lands within that
                        // real budget (the simulated clock stays before the
                        // deadline the whole time).
                        let started = std::time::Instant::now();
                        fx.wait_encoded_until(target_due);
                        latencies_us.push(started.elapsed().as_micros() as u64);
                    }
                    if after == target_due {
                        next_round += 1;
                    }
                }
                assert!(fx.settle(200), "all {W45_ROUNDS} rounds settle for {group}/{lead_us}/{fps}");
                let wall_ms = wall.elapsed().as_millis();
                let assembled = fx.events(EventKind::RoundAssembled);
                assert_eq!(assembled.len(), W45_ROUNDS, "{group}/{lead_us}/{fps}: one assembled event per round");
                let requests = fx.transport.requests();
                assert_eq!(requests.len(), W45_ROUNDS, "{group}/{lead_us}/{fps}: one model request per round");
                let dropped = fx.events(EventKind::FrameDropped);
                let missing_events = fx.events(EventKind::FrameMissing);
                let dropped_reasons: Vec<String> = dropped
                    .iter()
                    .map(|e| e.data.to_string())
                    .collect();
                let missing_reasons: Vec<String> = missing_events
                    .iter()
                    .map(|e| e.data.to_string())
                    .collect();
                let captures = fx.dev.captures();
                let stats = fx.host.preroll().ready_stats();
                let mut complete_rounds = 0usize;
                let mut sum_planned = 0usize;
                let mut sum_filled = 0usize;
                let mut sum_unique = 0usize;
                let mut sum_missing = 0usize;
                let mut sum_ready_hits = 0usize;
                let mut sum_host_encodes = 0usize;
                let mut max_age = 0u64;
                let mut min_age = u64::MAX;
                let mut image_counts: Vec<usize> = Vec::new();
                for (index, event) in assembled.iter().enumerate() {
                    let m = &event.data["media"][0];
                    let planned = m["planned"].as_u64().unwrap();
                    let filled = m["filled"].as_u64().unwrap();
                    let unique = m["unique"].as_u64().unwrap();
                    let complete = m["complete"].as_bool().unwrap();
                    let missing = m["missing"].as_u64().unwrap();
                    let ready_hits = m["ready_hits"].as_u64().unwrap();
                    let host_encodes = m["post_trigger_encodes"].as_u64().unwrap();
                    let age = m["newest_age_us"].as_u64();
                    let images = content_images(&requests[index]).len();
                    for part in last_user_content(&requests[index]) {
                        if part["type"] == "input_image" {
                            assert_eq!(part["detail"], if low { "low" } else { "high" });
                        }
                    }
                    image_counts.push(images);
                    if complete { complete_rounds += 1; }
                    sum_planned += planned as usize;
                    sum_filled += filled as usize;
                    sum_unique += unique as usize;
                    sum_missing += missing as usize;
                    sum_ready_hits += ready_hits as usize;
                    sum_host_encodes += host_encodes as usize;
                    if let Some(age) = age {
                        max_age = max_age.max(age);
                        min_age = min_age.min(age);
                    }
                    println!(
                        "W4.5CONFIG group={group} lead_us={lead_us} fps={fps} round={index} planned={planned} filled={filled} unique={unique} complete={complete} missing={missing} age_us={age:?} ready_hits={ready_hits} host_encodes={host_encodes} offsets={:?}",
                        m["frame_offsets_us"],
                    );
                }
                let max_latency = latencies_us.iter().copied().max().unwrap_or(0);
                let min_latency = latencies_us.iter().copied().min().unwrap_or(0);
                println!(
                    "W4.5SUMMARY group={group} lead_us={lead_us} effective_lead_us={eff_lead} fps={fps} rounds={W45_ROUNDS} complete_rounds={complete_rounds} planned={sum_planned} filled={sum_filled} unique={sum_unique} missing={sum_missing} ready_hits={sum_ready_hits} host_encodes={sum_host_encodes} ready_stats_hits={} ready_stats_misses={} ready_stats_rejected={} image_url_calls={} captures={captures} captures_expected={} age_min_us={} age_max_us={max_age} latency_min_us={min_latency} latency_max_us={max_latency} wall_ms={wall_ms} dropped_events={} missing_events={}",
                    stats.hits, stats.misses, stats.rejected,
                    fx.host.image_url_calls(),
                    W45_ROUNDS * per_round_planned,
                    if min_age == u64::MAX { 0 } else { min_age },
                    dropped.len(), missing_events.len(),
                );
                if !dropped.is_empty() { println!("W4.5DROPPED group={group} lead_us={lead_us} fps={fps}: {:?}", dropped_reasons); }
                if !missing_events.is_empty() { println!("W4.5MISSING group={group} lead_us={lead_us} fps={fps}: {:?}", missing_reasons); }
                if !latencies_us.is_empty() {
                    println!("W4.5LATENCY group={group} lead_us={lead_us} fps={fps} effective_lead_us={eff_lead} samples_us={latencies_us:?}");
                }
                total_rows += W45_ROUNDS;
                if lead_us == 0 {
                    // Lead zero cannot have the deadline frame ready before the
                    // deadline. Every round must degrade explicitly: no image,
                    // every planned position missing, no encode on the host.
                    total_degraded += W45_ROUNDS;
                    assert_eq!(complete_rounds, 0, "{group}/0/{fps}: lead 0 degrades");
                    assert_eq!(sum_filled, 0, "{group}/0/{fps}");
                    assert_eq!(sum_unique, 0, "{group}/0/{fps}");
                    assert_eq!(sum_ready_hits, 0, "{group}/0/{fps}");
                    assert_eq!(sum_host_encodes, 0, "{group}/0/{fps}");
                    assert_eq!(sum_planned, W45_ROUNDS * per_round_planned, "{group}/0/{fps}");
                    assert_eq!(sum_missing, sum_planned, "{group}/0/{fps}: missing==planned");
                    assert!(image_counts.iter().all(|&n| n == 0), "{group}/0/{fps}: degraded requests carry no image: {image_counts:?}");
                } else {
                    // Supported configuration under sufficient resources: every
                    // round of the tier is a complete window served from the
                    // ready store with no post-trigger host encode and no drop
                    // or missing event. Latency must fit the effective lead.
                    total_supported += W45_ROUNDS;
                    assert_eq!(complete_rounds, W45_ROUNDS, "{group}/{lead_us}/{fps}: all rounds complete");
                    assert_eq!(sum_planned, sum_filled, "{group}/{lead_us}/{fps}: planned==filled");
                    assert_eq!(sum_filled, sum_unique, "{group}/{lead_us}/{fps}: filled==unique");
                    assert_eq!(sum_missing, 0, "{group}/{lead_us}/{fps}: no missing");
                    assert_eq!(sum_ready_hits, W45_ROUNDS * formats.len(), "{group}/{lead_us}/{fps}: every image from ready store");
                    assert_eq!(sum_host_encodes, 0, "{group}/{lead_us}/{fps}: no host encode after trigger");
                    assert_eq!(stats.hits as usize, W45_ROUNDS * formats.len(), "{group}/{lead_us}/{fps}: ready stats hits");
                    assert_eq!(fx.host.image_url_calls(), 0, "{group}/{lead_us}/{fps}: host encoded nothing");
                    assert_eq!(captures, W45_ROUNDS * per_round_planned, "{group}/{lead_us}/{fps}: one capture per planned instant");
                    assert!(image_counts.iter().all(|&n| n == formats.len()), "{group}/{lead_us}/{fps}: every request carries {formats:?}: {image_counts:?}");
                    assert!(dropped.is_empty(), "{group}/{lead_us}/{fps}: no dropped frames in a supported tier");
                    assert!(missing_events.is_empty(), "{group}/{lead_us}/{fps}: no missing events in a supported tier");
                    assert!(age_ok(max_age, eff_lead), "{group}/{lead_us}/{fps}: newest age {max_age} exceeds effective lead {eff_lead}");
                    assert_eq!(max_latency, latencies_us.iter().copied().max().unwrap_or(0));
                    assert!(
                        max_latency <= eff_lead,
                        "{group}/{lead_us}/{fps}: prepared block latency {max_latency} us must fit effective lead {eff_lead} us: {latencies_us:?}"
                    );
                }
            }
        }
    }
    println!("W4.5TOTAL rounds={total_rows} supported_rounds={total_supported} degraded_rounds={total_degraded}");
    assert_eq!(total_rows, 24 * W45_ROUNDS);
    assert_eq!(total_supported, 16 * W45_ROUNDS);
    assert_eq!(total_degraded, 8 * W45_ROUNDS);
}

fn age_ok(age: u64, eff_lead: u64) -> bool {
    // The newest frame was sampled at the effective lead before its instant.
    age <= eff_lead + 5_000
}
