//! Shared capture-device and host-fixture harness for `verify_video.rs` and
//! `w4_high_fps.rs`.
//!
//! `w4_high_fps.rs` originally copied this harness verbatim from `verify_video.rs`.
//! Both integration tests now include this file with
//! `#[path = "video_harness/shared.rs"] mod shared;`, so it is not an
//! integration test target of its own. Test cases, assertions, timeouts and
//! file-specific helpers stay in the two test files.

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
            BlockKind, BlockSpec, FeedSpec as ContractFeed,
            FeedWindow, Protocol,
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

pub(crate) const NOW: u64 = 10_000_000;
pub(crate) const MS: u64 = 1_000;
pub(crate) const STEP_US: u64 = 1_000;
pub(crate) const VIEW_W: u32 = 64;
pub(crate) const VIEW_H: u32 = 48;

// ---------------------------------------------------------------------------
// Synthetic device
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum GeometryMode {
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
pub(crate) struct DevPlan {
    pub(crate) geometry: GeometryMode,
    /// Explicit `started_us` per capture request, in request order; missing
    /// entries report the host instant at which the request was sent.
    pub(crate) started: Vec<u64>,
    /// Capture request indices (1-based) whose replies are held until the test
    /// releases them.
    pub(crate) held_captures: Vec<usize>,
    /// Capture request indices answered with `ResponseBody::Failed`.
    pub(crate) failed_captures: Vec<usize>,
    /// Capture request indices that are never answered.
    pub(crate) dropped_captures: Vec<usize>,
    /// Change the wire encoding without changing the sample or its geometry.
    pub(crate) encode: Option<fn(usize, &mut Frame)>,
}

impl Default for DevPlan {
    fn default() -> Self {
        Self {
            geometry: GeometryMode::Faithful,
            started: Vec::new(),
            held_captures: Vec::new(),
            failed_captures: Vec::new(),
            dropped_captures: Vec::new(),
            encode: None,
        }
    }
}

pub(crate) struct DevState {
    pub(crate) plan: DevPlan,
    pub(crate) scene: adapter::SceneInfo,
    pub(crate) caps: Caps,
    pub(crate) next_ticket: u64,
    pub(crate) requests: Vec<(Ticket, DeviceRequest, u64)>,
    pub(crate) messages: VecDeque<DeviceMessage>,
    pub(crate) held: Vec<(usize, DeviceMessage)>,
    pub(crate) release_held: bool,
    pub(crate) captures: usize,
    pub(crate) estops: Vec<String>,
}

/// A recording device whose capture replies are scripted: geometry mode,
/// sampling instants and failures are chosen by the test.
pub(crate) struct Dev {
    state: Mutex<DevState>,
}

impl Dev {
    pub(crate) fn new(scene: adapter::SceneInfo, plan: DevPlan) -> Arc<Self> {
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

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, DevState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn requests(&self) -> Vec<(Ticket, DeviceRequest, u64)> {
        self.lock().requests.clone()
    }

    pub(crate) fn capture_requests(&self) -> Vec<CaptureRequest> {
        self.lock()
            .requests
            .iter()
            .filter_map(|(_, request, _)| match request {
                DeviceRequest::Capture(capture) => Some(capture.clone()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn captures(&self) -> usize {
        self.lock().captures
    }

    pub(crate) fn estops(&self) -> Vec<String> {
        self.lock().estops.clone()
    }

    pub(crate) fn release_held(&self) {
        self.lock().release_held = true;
    }

    pub(crate) fn push(&self, message: DeviceMessage) {
        self.lock().messages.push_back(message);
    }
}

pub(crate) fn synthetic_pixels(width: u32, height: u32, sequence: u64, captured_us: u64) -> Vec<u8> {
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

pub(crate) fn faithful_geometry(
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

pub(crate) fn build_capture(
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
                    let (mut frame, geometry, started) = build_capture(
                        &state.plan.geometry,
                        &request,
                        &scene,
                        index,
                        started,
                    );
                    if let Some(encode) = state.plan.encode {
                        encode(index, &mut frame);
                    }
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

pub(crate) fn open_policy() -> SecurityPolicy {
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

pub(crate) fn scene_with(width: u32, height: u32, dpr: f64) -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport {
        w: width,
        h: height,
        dpr,
    };
    info
}

pub(crate) fn small_scene() -> adapter::SceneInfo {
    scene_with(VIEW_W, VIEW_H, 1.0)
}

pub(crate) struct Fixture {
    pub(crate) host: Host,
    pub(crate) dev: Arc<Dev>,
    pub(crate) clock: Arc<ManualClock>,
    pub(crate) transport: ScriptedTransport,
    pub(crate) log: Arc<Mutex<Vec<ProgProbe>>>,
}
impl Fixture {
    pub(crate) fn new(plan: DevPlan) -> Self {
        Self::build(small_scene(), plan, None, |_| {})
    }

    pub(crate) fn with_tune(plan: DevPlan, tune: impl FnOnce(&mut HostConfig)) -> Self {
        Self::build(small_scene(), plan, None, tune)
    }

    pub(crate) fn with_scene(scene: adapter::SceneInfo, plan: DevPlan) -> Self {
        Self::build(scene, plan, None, |_| {})
    }

    pub(crate) fn with_scene_tune(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build(scene, plan, None, tune)
    }

    pub(crate) fn with_programs(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        registry: ProgramRegistry,
        log: Arc<Mutex<Vec<ProgProbe>>>,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build_with(scene, plan, Some(registry), log, tune)
    }

    pub(crate) fn build(
        scene: adapter::SceneInfo,
        plan: DevPlan,
        registry: Option<ProgramRegistry>,
        tune: impl FnOnce(&mut HostConfig),
    ) -> Self {
        Self::build_with(scene, plan, registry, Arc::new(Mutex::new(Vec::new())), tune)
    }

    pub(crate) fn build_with(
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

    pub(crate) fn wait_scene(&mut self) {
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
    pub(crate) fn step(&mut self) {
        let now = self.clock.advance(STEP_US);
        self.host.step(now);
        thread::sleep(Duration::from_micros(300));
    }

    /// Advance the injected clock by an explicit amount and step the host once.
    pub(crate) fn step_by(&mut self, us: u64) {
        let now = self.clock.advance(us);
        self.host.step(now);
        thread::sleep(Duration::from_micros(300));
    }

    /// Let asynchronously arriving capture replies and encoder results land
    /// without advancing the injected clock: host steps at the same instant
    /// until the prepared block for `deadline_us` exists or the real-time
    /// budget (one second) is spent.
    pub(crate) fn wait_encoded_until(&mut self, deadline_us: u64) {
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

    pub(crate) fn step_until(&mut self, until_us: u64) {
        while self.clock.now() < until_us {
            self.step();
        }
    }

    /// Step until `done` holds or `limit_ms` of injected time passed.
    pub(crate) fn run_until(&mut self, limit_ms: u64, done: impl Fn(&Self) -> bool) -> bool {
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
    pub(crate) fn settle(&mut self, limit_ms: u64) -> bool {
        self.run_until(limit_ms, |f| {
            f.host.rounds().is_empty()
                && f.host.llm_rounds().is_empty()
                && !f.host.programs_busy()
        })
    }

    /// Step up to `at_us` and then until no round is in flight.
    pub(crate) fn settle_at(&mut self, at_us: u64, limit_ms: u64) -> bool {
        if self.clock.now() < at_us {
            self.step_until(at_us);
        }
        self.settle(limit_ms)
    }

    /// Step up to a deadline and then until no round is in flight. Unlike
    /// `settle`, this does not return before the deadline just because nothing
    /// is in flight yet.
    pub(crate) fn fire_round(&mut self, deadline_us: u64, limit_ms: u64) -> bool {
        if self.clock.now() < deadline_us {
            self.step_until(deadline_us);
        }
        self.settle(limit_ms)
    }

    pub(crate) fn wait_block(&mut self, deadline_us: u64, limit_ms: u64) -> Option<PreparedBlock> {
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

    pub(crate) fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    pub(crate) fn take(&mut self, request: &BlockRequest) -> Option<PreparedBlock> {
        let mut preroll = std::mem::take(self.host.preroll_mut());
        let bus = self.host.bus().clone();
        let taken = preroll.take(self.host.kernel(), request, self.clock.now(), &bus);
        *self.host.preroll_mut() = preroll;
        taken
    }

    pub(crate) fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
            .expect("the Trigger registers")
    }
}

// ---------------------------------------------------------------------------
// Request and event helpers
// ---------------------------------------------------------------------------

pub(crate) fn last_user_content(request: &ModelRequest) -> Vec<Value> {
    request
        .input
        .iter()
        .rev()
        .find(|item| item["role"] == "user" && item["content"].is_array())
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn content_images(request: &ModelRequest) -> Vec<String> {
    last_user_content(request)
        .iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn content_texts(request: &ModelRequest) -> Vec<String> {
    last_user_content(request)
        .iter()
        .filter(|part| part["type"] == "input_text")
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn expected_url(pixels: &[u8], width: u32, height: u32, quality: u8) -> String {
    let jpeg = codec::encode_jpeg(pixels, width, height, quality).expect("a valid frame encodes");
    format!(
        "data:image/jpeg;base64,{}",
        adapter::base64_encode(&jpeg)
    )
}

pub(crate) fn event_json(events: &[ObsEvent]) -> Vec<String> {
    events.iter().map(|event| event.data.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Trigger and feed builders
// ---------------------------------------------------------------------------

pub(crate) fn preroll_window(preroll_ms: u64, fps: f64) -> FeedWindow {
    FeedWindow {
        preroll_ms: Some(preroll_ms),
        fps: Some(fps),
        ..FeedWindow::default()
    }
}

pub(crate) fn feed_cfg(id: u32, window: FeedWindow, formats: &[&str]) -> ContractFeed {
    ContractFeed {
        id,
        window,
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..ContractFeed::default()
    }
}

pub(crate) fn feed_with_roi(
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

pub(crate) fn model_trigger_cfg(first_ms: u64, period_ms: Option<u64>, feeds: Vec<ContractFeed>) -> TriggerConfig {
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

pub(crate) fn block_request(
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

pub(crate) fn viewport_roi() -> Roi {
    Roi::new(0, 0, VIEW_W, VIEW_H).expect("a viewport")
}

// ---- program probes (scope 7) ---------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ProgProbe {
    /// `latest_frame()` as the program saw it.
    pub(crate) latest: Option<StoredFrame>,
    /// `frame_roi(roi)` as the program saw it.
    pub(crate) roi: Option<StoredFrame>,
    /// 0-based order of the program invocation.
    pub(crate) call: u64,
}

pub(crate) type ProgLog = Arc<Mutex<Vec<ProgProbe>>>;
