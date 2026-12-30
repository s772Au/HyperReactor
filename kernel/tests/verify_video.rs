//! T-VER-VIDEO: independent end-to-end acceptance of the video capture path.
//!
//! Black-box / grey-box only: every case runs the real `Host` with a manual
//! clock, a scripted model transport, a recording device and synthetic frames.
//! No browser, no network, no real model, no dependency on the main repository.
//!
//! The capture and encoding contracts are documented in `docs/ENCODINGS.md`.
//! Exercise the request as well as the intermediate timeline and prepared blocks.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, ActReply, ActStatus, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage,
        DeviceRequest, Failure, Frame, ImageGeometry, Rect, Response, ResponseBody, Scale, Ticket,
    },
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ConditionSpec, Edge, ExternalSpec, FeedSpec as ContractFeed,
            FeedWindow, LatestWindow, Policy as QueuePolicy, ProgramRef, Protocol, RenewMode,
            Roi as ConfigRoi, RpmClass, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        preroll::{BlockRequest, PreparedBlock},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingOutput, scene},
    },
    media::{
        codec,
        frame::StoredFrame,
        timeline::{
            self, MissingReason, Position, Scale as TimelineScale, Timeline, Window,
            FeedSpec as TimelineFeed,
        },
    },
    obs::{EventKind, ObsEvent},
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    roi::Roi,
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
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
    /// Change the wire encoding without changing the sample or its geometry.
    encode: Option<fn(usize, &mut Frame)>,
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

    /// A fixture under a chosen transport and an admission that lets one
    /// ordinary model round hold the only concurrency slot: the tests of
    /// `input.blocks[*].sample_at` need a periodic round whose scheduled
    /// deadline passed while the round was refused for concurrency.
    fn with_transport(plan: DevPlan, transport: ScriptedTransport) -> Self {
        let dev = Dev::new(small_scene(), plan);
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        config.device.wake_poll_us = 50;
        config.device.idle_poll_us = 200;
        config.preroll.retention_us = 60_000_000;
        config.concurrency.admission = Some(hyperreactor_kernel::host::config::AdmissionConfig {
            base_rpm: 100,
            hard_rpm: 120,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        });
        config.security.policy = open_policy();
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(dev.clone());
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        deps.output = Arc::new(RecordingOutput::new());
        let host = Host::new(config, deps);
        let mut fixture = Self {
            host,
            dev,
            clock,
            transport,
            log: Arc::new(Mutex::new(Vec::new())),
        };
        fixture.wait_scene();
        fixture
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

/// P01 appends volatile model-visible notices as trailing input_text parts
/// (for example "[HR_CLOCK] now_ms=..."). They are request-only tail data and
/// must never be mistaken for the stable configured prompt, image annotations,
/// history or archive content. Only a top-level input_text whose text starts
/// with a known volatile notice prefix is classified as volatile.
fn is_volatile_notice_part(part: &Value) -> bool {
    part["type"].as_str() == Some("input_text")
        && part["text"].as_str().is_some_and(|text| {
            text.starts_with("[HR_CLOCK]")
                || text.starts_with("[TG_AGING]")
                || text.starts_with("[SYS_GRACE]")
        })
}

/// The trailing volatile notice parts of the last user message, in order.
fn volatile_notice_parts(request: &ModelRequest) -> Vec<Value> {
    last_user_content(request)
        .into_iter()
        .filter(is_volatile_notice_part)
        .collect()
}

/// The stable content of the last user message with exactly the volatile
/// notice tail removed. Stable image/annotation order and counts are untouched;
/// a volatile-looking item is only accepted in the trailing notice tail, so
/// stable content hiding inside a known volatile prefix cannot be discarded.
fn stable_user_content(request: &ModelRequest) -> Vec<Value> {
    let content = last_user_content(request);
    let mut stable = Vec::new();
    let mut tail_started = false;
    for part in content {
        if is_volatile_notice_part(&part) {
            tail_started = true;
        } else {
            assert!(
                !tail_started,
                "volatile notices must be a trailing tail, not interleaved with stable content: {part}"
            );
            stable.push(part);
        }
    }
    stable
}

/// Assert the normal P01 volatile clock is present in the trailing tail, is
/// well formed, and exactly one clock exists (never one copied from history).
fn assert_clock_notice_tail(request: &ModelRequest) -> String {
    let volatile = volatile_notice_parts(request);
    let clocks: Vec<&str> = volatile
        .iter()
        .filter_map(|part| part["text"].as_str())
        .filter(|text| text.starts_with("[HR_CLOCK]"))
        .collect();
    assert_eq!(
        clocks.len(),
        1,
        "exactly one volatile clock tail part is present: {volatile:?}"
    );
    let clock = clocks[0];
    let rest = clock
        .strip_prefix("[HR_CLOCK] now_ms=")
        .unwrap_or_else(|| panic!("clock tail is well formed: {clock:?}"));
    assert!(
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
        "clock tail has an integer millisecond reading: {clock:?}"
    );
    clock.to_owned()
}

/// Volatile notices may exist only in the stripped tail; stable prompt,
/// image annotation and other stable input_text parts must not contain them.
fn assert_no_volatile_markers_in_stable(stable: &[Value]) {
    for part in stable {
        if part["type"].as_str() == Some("input_text") {
            if let Some(text) = part["text"].as_str() {
                for marker in ["[HR_CLOCK]", "[TG_AGING]", "[SYS_GRACE]"] {
                    assert!(
                        !text.contains(marker),
                        "volatile {marker} leaked into stable content instead of the removable tail: {text}"
                    );
                }
            }
        }
    }
}

/// The volatile clock and other P01 notices are request-only: committed archive
/// items must not contain them. All-features verification inspects the actual
/// archive branch after the round committed; non-sqlite builds have no archive
/// accessor and simply keep the stable-content assertion above.
#[cfg(feature = "sqlite")]
fn assert_volatile_notices_not_in_archive(fx: &mut Fixture, handle: Handle) {
    let now = fx.clock.now();
    let mut head = None;
    for _ in 0..200 {
        fx.host.step(now);
        if let Some(found) = fx.host.archive().head(Some(handle)) {
            head = Some(found);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let head = head.expect("the committed round has an archive head to inspect");
    let prefix = fx
        .host
        .archive()
        .prefix(head)
        .expect("the committed archive head has a prefix");
    let items: Vec<Value> = prefix.items().cloned().collect();
    assert!(
        !items.is_empty(),
        "the committed archive prefix has stable round material to inspect, so the volatile-marker absence assertion is not vacuous"
    );
    let bytes = serde_json::to_string(&items).expect("committed archive items serialize");
    for marker in ["[HR_CLOCK]", "[TG_AGING]", "[SYS_GRACE]"] {
        assert!(
            !bytes.contains(marker),
            "volatile {marker} leaked into committed archive items: {bytes}"
        );
    }
}
#[cfg(not(feature = "sqlite"))]
fn assert_volatile_notices_not_in_archive(_fx: &mut Fixture, _handle: Handle) {}

fn expected_url(pixels: &[u8], width: u32, height: u32, quality: u8) -> String {
    let jpeg = codec::encode_jpeg(pixels, width, height, quality).expect("a valid frame encodes");
    format!(
        "data:image/jpeg;base64,{}",
        adapter::base64_encode(&jpeg)
    )
}

fn block_urls(block: &PreparedBlock) -> Vec<String> {
    // Expected payload uses the quality actually carried by the planned block:
    // the declared capture-feed quality, not the device request quality.
    block
        .images
        .iter()
        .map(|image| expected_url(&image.pixels, image.width, image.height, block.quality))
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

#[test]
fn full_chain_periodic_trigger_serves_the_request_from_its_ready_block() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 77;
    });
    let mut feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    feed.quality = 20;
    feed.detail = hyperreactor_kernel::contract::config::Detail::Low;
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), Some(due));

    let block = fx
        .wait_block(due, 500)
        .expect("the ready block is prepared before the deadline");
    assert!(
        fx.clock.now() < due,
        "the block is prepared before the deadline: now {} due {due}",
        fx.clock.now()
    );

    // The block carries the due instant and the two instants before it, all
    // from the feed's own capture window.
    assert_eq!(block.trigger, handle);
    assert_eq!(block.version, 1);
    assert_eq!(block.deadline_us, due);
    assert_eq!(block.feed_id, "1");
    assert_eq!(block.formats, vec!["raw".to_owned()]);
    assert_eq!(block.frames.len(), 3, "three instants of 200 ms at 10 fps");
    assert!(block.missing.is_empty(), "{:?}", block.missing);
    assert!(!block.truncated);
    assert_eq!(block.geometry, Some(viewport_roi()));
    assert_eq!(block.dpr, Some(1.0));
    assert_eq!(block.scale, Some(Scale::Device));
    assert!(
        block.encoded_on.starts_with("hr-encode"),
        "encoded on an encoder pool thread: {}",
        block.encoded_on
    );
    assert_eq!(block.images.len(), 1, "one image per requested format");
    assert_eq!((block.images[0].width, block.images[0].height), (VIEW_W, VIEW_H));

    // Provenance: each selected frame was captured for its own instant of the
    // window: the lead of 50 ms (half of the 100 ms period) before it.
    let timeline: Vec<StoredFrame> = fx.host.preroll().timeline().frames().cloned().collect();
    let picked: Vec<&StoredFrame> = block
        .frames
        .iter()
        .map(|id| {
            timeline
                .iter()
                .find(|frame| frame.id == *id)
                .unwrap_or_else(|| panic!("frame {id} of the block is in the timeline"))
        })
        .collect();
    let captured: Vec<u64> = picked.iter().map(|frame| frame.captured_us).collect();
    assert_eq!(
        captured,
        vec![due - 250 * MS, due - 150 * MS, due - 50 * MS],
        "the three frames were sampled 50 ms before their instants"
    );
    for frame in &picked {
        assert_eq!(frame.geometry, viewport_roi());
        assert_eq!((frame.width, frame.height), (VIEW_W, VIEW_H));
        assert_eq!(frame.scene, 1);
        assert!(frame.captured_us <= due, "no frame after the anchor");
    }

    // The capture requests asked for the feed's rectangle in CSS pixels, at
    // device scale, with the host's device request quality (device.capture_quality).
    let captures = fx.dev.capture_requests();
    assert_eq!(captures.len(), 3, "one capture per instant");
    for request in &captures {
        assert_eq!(
            request.roi,
            Some(Rect {
                x: 0,
                y: 0,
                width: VIEW_W,
                height: VIEW_H
            })
        );
        assert_eq!(request.scale, Scale::Device);
        assert_eq!(request.quality, 77);
    }

    // The request URL is the JPEG of this block's encoded image at the feed's
    // declared quality (20), not the device's capture-request quality (77).
    let image = &block.images[0];
    assert_eq!(block.quality, 20, "the prepared block carries the declared feed quality");
    let expected = expected_url(&image.pixels, image.width, image.height, 20);
    let with_device_quality = expected_url(&image.pixels, image.width, image.height, 77);
    assert_ne!(
        expected, with_device_quality,
        "the two qualities produce different JPEG URLs"
    );

    // The round fires at the deadline and takes its prepared block.
    assert!(fx.fire_round(due, 300), "the model round ends");
    let requests = fx.transport.requests();
    assert_eq!(
        requests.len(),
        1,
        "one model request; events: {:?}",
        fx.host
            .bus()
            .snapshot(0)
            .iter()
            .map(|event| format!("{} {}", event.kind.as_str(), event.data))
            .collect::<Vec<_>>()
    );
    let content = stable_user_content(&requests[0]);
    assert_no_volatile_markers_in_stable(&content);
    let _clock = assert_clock_notice_tail(&requests[0]);
    assert_eq!(
        content.len(),
        3,
        "one stable text block, one image and its annotation note (volatile clock removed): {content:?}"
    );
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[0]["text"], "describe what changed");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["image_url"].as_str(), Some(expected.as_str()));
    assert_eq!(content[2]["type"], "input_text");
    let note = content[2]["text"].as_str().expect("annotation note");
    assert!(note.contains("kind=base") && note.contains("clickable=true"), "{note}");
    assert!(note.contains("Image annotations"), "{note}");
    assert!(
        content.iter().all(|part| part["type"] != "input_file"),
        "no other representation is invented"
    );

    let stats = fx.host.preroll().ready_stats();
    assert!(
        stats.hits >= 1,
        "the request took its URL from the ready store: {stats:?}"
    );
    assert_eq!(
        fx.host.image_url_calls(),
        0,
        "the host thread did not encode the block it took"
    );
    assert!(
        fx.host.preroll().prepared().is_empty(),
        "the round consumed the prepared block"
    );
    assert_eq!(fx.events(EventKind::RoundAssembled).len(), 1);
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
    assert_eq!(fx.events(EventKind::RoundFinished).len(), 1);
    assert!(fx.events(EventKind::RoundAborted).is_empty());
    assert!(
        !fx.events(EventKind::FrameSelected).is_empty(),
        "the selection is observable"
    );

    // The raw encoder copies the latest frame; its base annotation names that
    // source frame (sequence 3, captured at due - 50 ms), which pins the
    // provenance of the encoded pixels to the last selected frame.
    let note = image
        .annotations
        .first()
        .expect("the raw image carries its clickable base annotation");
    assert_eq!(note.kind, "base");
    assert!(note.clickable);
    assert!(
        note.label.contains("seq=3") && note.label.contains("captured_us=10950000"),
        "the raw image names its latest source frame (seq 3, captured_us 10950000): {}",
        note.label
    );
    assert_volatile_notices_not_in_archive(&mut fx, handle);
}

#[test]
fn w4_estop_reports_media_work_in_flight_separately_from_prepared_blocks() {
    // The first capture request is held by the device: it is in flight when
    // the host is stopped. No prepared block exists yet.
    let mut plan = DevPlan::default();
    plan.held_captures = vec![1];
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(11_000, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.step_until(NOW + 760 * MS);
    assert!(
        fx.host.preroll().prepared().is_empty(),
        "no block is ready yet"
    );
    let inflight = fx.host.preroll().inflight();
    assert!(inflight >= 1, "a capture is in flight at the stop: {inflight}");
    fx.host.estop("panel stop");
    let estops = fx.events(EventKind::Estop);
    let event = estops.last().expect("the stop event");
    assert_eq!(
        event.data["media_inflight"].as_u64(),
        Some(inflight as u64),
        "in-flight media work is listed separately at the stop: {:?}",
        event.data
    );
    assert_eq!(fx.host.preroll().planned(), 0, "the stop clears the plan");
    assert!(fx.host.preroll().prepared().is_empty());
}

#[test]
fn full_chain_once_trigger_delivers_its_prepared_block() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(2, preroll_window(200, 10.0), &["raw"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), Some(due));

    let block = fx
        .wait_block(due, 500)
        .expect("the ready block is prepared before the one-shot deadline");
    assert!(fx.clock.now() < due);
    assert_eq!(block.frames.len(), 3);
    let expected = block_urls(&block);
    assert_eq!(expected.len(), 1);

    assert!(fx.fire_round(due, 300), "the one-shot round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]), expected);
    assert_eq!(fx.host.image_url_calls(), 0);
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
    assert!(fx.events(EventKind::RoundAborted).is_empty());
    // The one-shot Trigger does not fire a second time.
    let extra = fx.clock.now();
    fx.step_until(extra + 1_500 * MS);
    assert_eq!(fx.transport.requests().len(), 1, "no second round");
    assert_eq!(fx.dev.captures(), 3, "no further captures");
}

// ---------------------------------------------------------------------------
// Scope 2: multiple formats in one feed
// ---------------------------------------------------------------------------

const ALL_FORMATS: [&str; 9] = [
    "raw", "flow", "rgb", "rank", "slit", "boxes", "glyph", "trail", "grid",
];

#[cfg(feature = "browser-host")]
fn png_sample(_: usize, frame: &mut Frame) {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, frame.w, frame.h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header().unwrap().write_image_data(&frame.bytes).unwrap();
    frame.format = "png".to_owned();
    frame.bytes = bytes;
}

#[cfg(feature = "browser-host")]
#[test]
fn png_captures_keep_the_original_samples_and_reach_the_model_as_jpeg() {
    let due = 11_000 * MS;
    let plan = DevPlan { encode: Some(png_sample), ..DevPlan::default() };
    let mut fx = Fixture::with_tune(plan, |config| config.device.capture_format = "png".into());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw", "flow"]);
    fx.register(0, model_trigger_cfg(due / MS, Some(1_000), vec![feed]));
    let block = fx.wait_block(due, 600).expect("prepare PNG samples before the deadline");
    assert_eq!(block.frames.len(), 3);
    assert_eq!(block.images.len(), 2, "{:?}", block.missing);
    assert!(block.missing.is_empty());
    let requests = fx.dev.capture_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.format == "png"));
    let frames: Vec<_> = fx.host.preroll().timeline().frames().collect();
    assert_eq!(frames.len(), 3);
    for (index, frame) in frames.into_iter().enumerate() {
        assert!(frame.encoded && frame.pixels.starts_with(b"\x89PNG\r\n\x1a\n"));
        let expected = synthetic_pixels(frame.width, frame.height, index as u64 + 2, frame.captured_us);
        assert_eq!(codec::rgba8(frame).unwrap().as_ref(), expected);
        if index == 2 {
            assert_eq!(block.images[0].pixels, expected);
        }
    }
    let expected = block_urls(&block);
    assert!(fx.fire_round(due, 300));
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]), expected);
    for url in expected {
        w46_decode(&url, 64, 48);
    }
}

#[cfg(feature = "browser-host")]
#[test]
fn png_label_mismatches_do_not_replace_valid_samples_or_stall_the_round() {
    let due = 11_000 * MS;
    let plan = DevPlan {
        encode: Some(|index, frame| {
            if index == 3 {
                frame.bytes = codec::encode_jpeg(&frame.bytes, frame.w, frame.h, 80).unwrap();
                frame.format = "png".into();
            } else {
                png_sample(index, frame);
                if index == 2 {
                    frame.format = "jpeg".into();
                }
            }
        }),
        ..DevPlan::default()
    };
    let mut fx = Fixture::with_tune(plan, |config| config.device.capture_format = "png".into());
    let feed = feed_cfg(1, preroll_window(300, 10.0), &["raw"]);
    fx.register(0, model_trigger_cfg(due / MS, Some(1_000), vec![feed]));
    fx.step_until(due + 20 * MS);
    let _ = fx.settle(200);
    assert_eq!(fx.host.preroll().timeline().frames().count(), 2);
    let missing = fx.events(EventKind::FrameMissing);
    let mismatches = missing.iter().filter(|event| {
        event.data["detail"] == "capture format disagrees with PNG signature"
    });
    assert_eq!(mismatches.count(), 2);
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1);
}

#[cfg(feature = "browser-host")]
#[test]
fn png_capture_geometry_mismatch_is_rejected_before_publication() {
    // A custom Device can return a reply without passing through the wire
    // parser. The PNG and frame agree, but the reported image is half as wide.
    let due = 11_000 * MS;
    let plan = DevPlan {
        encode: Some(|index, frame| {
            if index == 2 {
                frame.w *= 2;
                frame.bytes = synthetic_pixels(frame.w, frame.h, index as u64 + 1, 0);
            }
            png_sample(index, frame);
        }),
        ..DevPlan::default()
    };
    let mut fx = Fixture::with_tune(plan, |config| config.device.capture_format = "png".into());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    fx.register(0, model_trigger_cfg(due / MS, Some(1_000), vec![feed]));
    fx.step_until(due + 20 * MS);
    let _ = fx.settle(200);
    let frames: Vec<_> = fx.host.preroll().timeline().frames().collect();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|frame| (frame.width, frame.height) == (64, 48)));
    assert!(fx.events(EventKind::FrameMissing).iter().any(|event| {
        event.data["detail"] == "capture image size disagrees with geometry"
    }));
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1);
}

#[test]
fn all_nine_formats_from_one_feed_reach_the_request_in_config_order() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(7, preroll_window(400, 10.0), &ALL_FORMATS);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);

    let block = fx
        .wait_block(due, 600)
        .unwrap_or_else(|| {
            panic!(
                "the nine-format block is prepared before the deadline; prepared {:?}, dropped {:?}, missing {:?}",
                fx.host.preroll().prepared().len(),
                event_json(&fx.events(EventKind::FrameDropped)),
                event_json(&fx.events(EventKind::FrameMissing)),
            )
        });
    assert!(fx.clock.now() < due, "prepared before the deadline");
    assert_eq!(block.trigger, handle);
    assert_eq!(block.formats, ALL_FORMATS.map(str::to_owned).to_vec());
    assert_eq!(block.images.len(), 9, "one encoded image per requested format");
    assert_eq!(block.frames.len(), 5, "five instants of 400 ms at 10 fps");
    assert!(block.missing.is_empty(), "{:?}", block.missing);

    // Parsed geometry expectations from docs/ENCODINGS.md at the default
    // parameters for a 64 x 48 source: grid halves each cell (32 x 24) and
    // adds a 2 px gap; slit-yt adds a 64 px band on the right.
    let expectations: [(&str, u32, u32); 9] = [
        ("raw", 64, 48),
        ("flow", 64, 48),
        ("rgb", 64, 48),
        ("rank", 64, 48),
        ("slit", 128, 48),
        ("boxes", 64, 48),
        ("glyph", 64, 48),
        ("trail", 64, 48),
        ("grid", 66, 50),
    ];
    for (index, (name, width, height)) in expectations.iter().enumerate() {
        let image = &block.images[index];
        assert_eq!(
            (image.width, image.height),
            (*width, *height),
            "{name} output dimensions"
        );
        assert_eq!(
            image.pixels.len(),
            (*width as usize) * (*height as usize) * 4,
            "{name} RGBA8 length"
        );
    }

    // Annotations, per docs/ENCODINGS.md section 0.7 and each format section:
    // the first annotation is the base, overlays are not clickable, grid cells
    // are clickable and carry the parsed time label.
    let kinds = |index: usize| -> Vec<(String, bool)> {
        block.images[index]
            .annotations
            .iter()
            .map(|note| (note.kind.clone(), note.clickable))
            .collect()
    };
    // 0 raw
    assert_eq!(kinds(0), vec![("base".to_owned(), true)]);
    // 1 flow: base + optional arrows, all arrows non-clickable.
    assert_eq!(kinds(1)[0], ("base".to_owned(), true));
    assert!(kinds(1)[1..].iter().all(|(kind, clickable)| kind == "flow_arrow" && !clickable));
    // 2 rgb
    assert_eq!(kinds(2), vec![("base".to_owned(), true)]);
    // 3 rank: the base is not clickable.
    assert_eq!(kinds(3), vec![("base".to_owned(), false)]);
    // 4 slit: base + one non-clickable band.
    assert_eq!(
        kinds(4),
        vec![("base".to_owned(), true), ("slit_band".to_owned(), false)]
    );
    // 5 boxes (overlay is the default layout): base + non-clickable box/label.
    assert_eq!(kinds(5)[0], ("base".to_owned(), true));
    assert!(
        kinds(5)[1..]
            .iter()
            .all(|(kind, clickable)| (kind == "change_box" || kind == "change_label") && !clickable),
        "boxes annotations: {:?}",
        kinds(5)
    );
    assert!(kinds(5).len() > 1, "the moving block produces change boxes");
    // 6 glyph: no interaction events are wired, so only the base is present.
    assert_eq!(
        kinds(6),
        vec![("base".to_owned(), true)],
        "glyph currently receives no interaction events"
    );
    // 7 trail: base + non-clickable ghost/scroll-guard annotations.
    assert_eq!(kinds(7)[0], ("base".to_owned(), true));
    assert!(
        kinds(7)[1..]
            .iter()
            .all(|(kind, clickable)| (kind == "trail_ghost" || kind == "scroll_guard") && !clickable),
        "trail annotations: {:?}",
        kinds(7)
    );
    // 8 grid: four clickable cells with 4 non-clickable labels. The five
    // frames are 100 ms apart; the grid picks indices 0, 1, 2, 4 (k*(n-1)/3),
    // so the parsed labels are #1 0.00s, #2 +0.10s, #3 +0.20s, #4 +0.40s.
    let grid = kinds(8);
    assert_eq!(grid.len(), 8, "4 cells and 4 labels: {grid:?}");
    for cell in 0..4 {
        assert_eq!(grid[cell * 2], ("grid_cell".to_owned(), true));
        assert_eq!(grid[cell * 2 + 1], ("grid_label".to_owned(), false));
        let label = &block.images[8].annotations[cell * 2].label;
        assert!(
            label.contains("frame seq ") && label.contains("captured_us="),
            "the cell label names its source frame: {label}"
        );
    }
    let labels: Vec<&str> = block.images[8]
        .annotations
        .iter()
        .filter(|note| note.kind == "grid_cell")
        .map(|note| note.label.as_str())
        .collect();
    assert!(labels[0].contains("#1 0.00s"), "{}", labels[0]);
    assert!(labels[1].contains("#2 +0.10s"), "{}", labels[1]);
    assert!(labels[2].contains("#3 +0.20s"), "{}", labels[2]);
    assert!(labels[3].contains("#4 +0.40s"), "{}", labels[3]);
    // The parsed frame seq is 1, 2, 3, 5: captures are the five instants.
    let captured: Vec<u64> = block
        .images[8]
        .annotations
        .iter()
        .filter(|note| note.kind == "grid_cell")
        .map(|note| {
            let start = note.label.find("captured_us=").expect("the label names captured_us") + 12;
            let end = note.label[start..]
                .find([';', ' ', ','])
                .map_or(note.label.len(), |offset| start + offset);
            note.label[start..end].parse::<u64>().expect("a parsed captured_us")
        })
        .collect();
    assert_eq!(
        captured,
        vec![
            due - 450 * MS,
            due - 350 * MS,
            due - 250 * MS,
            due - 50 * MS
        ]
    );

    let expected_urls = block_urls(&block);
    assert_eq!(expected_urls.len(), 9);

    assert!(fx.fire_round(due, 300), "the round with nine images ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let images = content_images(&requests[0]);
    assert_eq!(
        images, expected_urls,
        "all nine images reach the request in the order of formats"
    );
    let content = stable_user_content(&requests[0]);
    assert_no_volatile_markers_in_stable(&content);
    let _clock = assert_clock_notice_tail(&requests[0]);
    // W4.6: every image is followed directly by the text of its own
    // annotations (order, time, clickable regions); nothing else moves.
    assert_eq!(
        content.len(),
        19,
        "one stable text block and nine (image, annotation text) pairs (volatile clock removed): {:?}",
        content
            .iter()
            .map(|part| part["type"].clone())
            .collect::<Vec<_>>()
    );
    for index in 0..9 {
        assert_eq!(content[1 + index * 2]["type"], "input_image");
        assert_eq!(content[1 + index * 2]["image_url"], expected_urls[index]);
        let note = &content[2 + index * 2];
        assert_eq!(note["type"], "input_text");
        let text = note["text"].as_str().expect("annotation text");
        assert!(text.contains("annotations") && text.contains("clickable"), "{text}");
        assert!(text.contains("kind="), "{text}");
    }
    // Decode every image of the actual final request back to RGBA8 pixels and
    // check it is the encoded format output, not a placeholder or a neighbour.
    for (index, pixel_bytes) in block.images.iter().enumerate() {
        let decoded = w46_decode(&images[index], pixel_bytes.width, pixel_bytes.height);
        let count = decoded.chunks_exact(4).count();
        let difference: u64 = decoded
            .chunks_exact(4)
            .zip(pixel_bytes.pixels.chunks_exact(4))
            .map(|(left, right)| {
                (0..3)
                    .map(|channel| u64::from(left[channel].abs_diff(right[channel])))
                    .sum::<u64>()
            })
            .sum();
        let mean = difference as f64 / (count * 3) as f64;
        assert!(
            mean < 20.0,
            "format {} decoded from the final request differs from its encoded image: mean abs error {mean:.2}",
            block.image_formats[index]
        );
        assert!(decoded.chunks_exact(4).all(|pixel| pixel[3] == 255), "format {} alpha", block.image_formats[index]);
    }
    assert_eq!(
        fx.host.preroll().ready_stats().hits,
        9,
        "every image was served from its ready block"
    );
    assert_eq!(fx.host.image_url_calls(), 0);
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
    assert_volatile_notices_not_in_archive(&mut fx, handle);
}

#[test]
fn annotations_are_not_delivered_with_the_image_to_the_model() {
    // docs/ENCODINGS.md section 0.7 and `media::frame::EncodedImage` say the
    // annotations must accompany the encoded image. The host assembly keeps
    // only the image URL: this assertion is expected to fail until the host
    // carries the annotation text (order, time, clickable regions).
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    let block = fx.wait_block(due_ms * MS, 500).expect("a prepared block");
    let note = block.images[0]
        .annotations
        .first()
        .expect("the raw image has a base annotation")
        .clone();
    assert_eq!(note.kind, "base");
    assert!(note.clickable);

    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let content = last_user_content(&requests[0]);
    assert_eq!(content_images(&requests[0]).len(), 1);
    let texts = content_texts(&requests[0]);
    let delivered = texts.iter().any(|text| {
        text.contains(&note.label) || (text.contains("base") && text.contains("clickable"))
    });
    assert!(
        delivered,
        "the image's annotation ({:?}, clickable={}) must accompany the image in the request; text parts: {texts:?}",
        note.label, note.clickable
    );
}

// ---------------------------------------------------------------------------
// Scope 4: timeline windows under prepared and post-deadline sampling
// ---------------------------------------------------------------------------

const T_DUE: u64 = 20_000_000; // 20 s on the monotonic clock
const AREA_A: (i32, i32, u32, u32) = (0, 0, 64, 48);

fn area_roi() -> Roi {
    Roi::new(AREA_A.0, AREA_A.1, AREA_A.2, AREA_A.3).expect("a region")
}

fn timeline_frame(id: u64, at_us: u64, scene: u64, roi: Roi) -> StoredFrame {
    let (width, height) = roi.dimensions();
    StoredFrame {
        id,
        width,
        height,
        pixels: synthetic_pixels(width, height, id, at_us),
        encoded: false,
        captured_us: at_us,
        sequence: id,
        scene,
        geometry: roi,
    }
}

fn timeline_feed(window: Window) -> TimelineFeed {
    TimelineFeed::new("f", TimelineScale::Device, window).with_roi(area_roi())
}

fn ids(selection: &hyperreactor_kernel::media::timeline::Selection<'_>) -> Vec<u64> {
    selection.frames.iter().map(|frame| frame.id).collect()
}

fn missing_reasons(
    selection: &hyperreactor_kernel::media::timeline::Selection<'_>,
) -> Vec<(usize, MissingReason)> {
    selection
        .missing
        .iter()
        .map(|missing| {
            let index = match missing.position {
                Position::Instant { index, .. } => index,
                Position::Latest { slot } => slot,
                Position::Window => usize::MAX,
            };
            (index, missing.reason)
        })
        .collect()
}

#[test]
fn timeline_prepared_sampling_bounds_history_at_the_anchor_and_serves_early_anchor_frames() {
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    let roi = area_roi();
    let frames = [
        (1u64, T_DUE - 250_000),
        (2, T_DUE - 150_000),
        (3, T_DUE - 50_000),
        // Captured after the anchor: must never enter a historical window.
        (4, T_DUE + 10_000),
    ];
    for (id, at) in frames {
        assert!(matches!(
            timeline.push(timeline_frame(id, at, 1, roi)),
            hyperreactor_kernel::media::timeline::PushOutcome::Stored { .. }
        ));
    }

    let preroll = timeline_feed(Window::PrerollMs {
        preroll_ms: 200,
        fps: 10.0,
    });
    // Before the deadline: the anchor's frame is already there (captured at
    // the half-period boundary 50 ms early), the late frame is not.
    let prepared = timeline.select_prepared(&preroll, T_DUE, T_DUE - 40_000);
    assert_eq!(ids(&prepared), vec![1, 2, 3]);
    assert!(prepared.missing.is_empty(), "{:?}", prepared.missing);
    assert_eq!(prepared.window, hyperreactor_kernel::media::timeline::WindowKind::PrerollMs);
    assert_eq!(prepared.anchor_us, T_DUE);
    assert_eq!(prepared.bound_us, T_DUE - 40_000, "bound = min(anchor, now)");
    assert_eq!(prepared.actual_times, vec![T_DUE - 250_000, T_DUE - 150_000, T_DUE - 50_000]);
    // Parsed sample targets: the grid is deadline - k*step, 100 ms apart.
    let targets: Vec<(i64, Option<u64>, i64)> = prepared
        .samples
        .iter()
        .map(|sample| {
            let target = match sample.position {
                Position::Instant { target_us, .. } => target_us,
                other => panic!("unexpected position {other:?}"),
            };
            (target, sample.frame.map(|frame| frame.captured_us), sample.delta_us)
        })
        .collect();
    assert_eq!(
        targets,
        vec![
            ((T_DUE - 200_000) as i64, Some(T_DUE - 250_000), -50_000),
            ((T_DUE - 100_000) as i64, Some(T_DUE - 150_000), -50_000),
            (T_DUE as i64, Some(T_DUE - 50_000), -50_000),
        ]
    );
    assert_eq!(prepared.relative_times(), vec![-250_000, -150_000, -50_000]);
    assert_eq!(prepared.actual_fps, Some(10.0));
    assert!(!prepared.truncated);

    // After the deadline, a frame captured at anchor + 10 ms is still outside
    // the historical window: the anchor is the upper bound.
    let after = timeline.select_prepared(&preroll, T_DUE, T_DUE + 20_000);
    assert_eq!(ids(&after), vec![1, 2, 3]);
    assert!(after.missing.is_empty(), "{:?}", after.missing);
    assert_eq!(after.bound_us, T_DUE, "bound = min(anchor, now) = anchor");
    // The same holds for the ordinary deadline sampling.
    let normal = timeline.select_for_deadline(T_DUE, &preroll, T_DUE + 20_000);
    assert_eq!(ids(&normal), vec![1, 2, 3]);
    assert!(normal.missing.is_empty());

    // Scheduled late (now = deadline + 20 ms): the picture is still the one at
    // the anchor; the frame at +10 ms does not leak in.
    let late_schedule = timeline.select_for_deadline(T_DUE, &preroll, T_DUE + 20_000);
    assert!(
        late_schedule.frames.iter().all(|frame| frame.captured_us <= T_DUE),
        "no frame after the anchor enters a late-scheduled historical request"
    );

    // Before the deadline, the ordinary sampling reports the anchor NotYet:
    // only `select_prepared` serves an early-captured anchor frame.
    let plain = timeline.select_for_deadline(T_DUE, &preroll, T_DUE - 40_000);
    assert_eq!(ids(&plain), vec![1, 2]);
    assert_eq!(
        missing_reasons(&plain),
        vec![(2, MissingReason::NotYet)],
        "the anchor is NotYet to the deadline sampling before the deadline"
    );
    // `select(feed, now)` anchors at `now` itself, not at the deadline: with
    // now = T - 40 ms its window is [T - 240 ms, T - 40 ms] and all three
    // instants are served by the three frames present.
    let selected = timeline.select(&preroll, T_DUE - 40_000);
    assert_eq!(ids(&selected), vec![1, 2, 3]);
    assert!(selected.missing.is_empty(), "{:?}", selected.missing);

    // `at_ms`: an instant at the anchor is served by the early frame when the
    // prepared sampler looks; an instant after the anchor stays NotYet.
    let at_anchor = timeline_feed(Window::AtMs { at_ms: 0 });
    let at_prepared = timeline.select_prepared(&at_anchor, T_DUE, T_DUE - 40_000);
    assert_eq!(ids(&at_prepared), vec![3]);
    assert!(at_prepared.missing.is_empty());
    assert_eq!(at_prepared.samples[0].delta_us, -50_000);
    let at_after = timeline_feed(Window::AtMs { at_ms: 10 });
    let at_future = timeline.select_prepared(&at_after, T_DUE, T_DUE + 20_000);
    assert!(at_future.frames.is_empty(), "an instant after the anchor is never served");
    assert_eq!(
        missing_reasons(&at_future),
        vec![(0, MissingReason::NotYet)],
        "even now > anchor + 10 ms, the anchor bounds the historical window"
    );
    // `at_ms` picks the closest frame in either direction before the anchor.
    let at_earlier = timeline_feed(Window::AtMs { at_ms: -150 });
    let earlier = timeline.select_for_deadline(T_DUE, &at_earlier, T_DUE + 20_000);
    assert_eq!(ids(&earlier), vec![2]);
    assert_eq!(earlier.samples[0].delta_us, 0);
    let at_between = timeline_feed(Window::AtMs { at_ms: -200 });
    let between = timeline.select_for_deadline(T_DUE, &at_between, T_DUE + 20_000);
    // Target T-200 ms: frames at T-250 and T-150 are equidistant (50 ms);
    // the tie goes to the earlier frame.
    assert_eq!(ids(&between), vec![1]);
    assert_eq!(between.samples[0].delta_us, -50_000);

    // `range_ms`: the last instant is the anchor; before the deadline the
    // prepared sampler serves it with the early frame, the deadline sampler
    // reports it NotYet.
    let range = timeline_feed(Window::RangeMs {
        range_ms: [-200, 0],
        fps: 10.0,
    });
    let range_prepared = timeline.select_prepared(&range, T_DUE, T_DUE - 40_000);
    assert_eq!(ids(&range_prepared), vec![1, 2, 3]);
    assert!(range_prepared.missing.is_empty(), "{:?}", range_prepared.missing);
    let range_plain = timeline.select_for_deadline(T_DUE, &range, T_DUE - 40_000);
    assert_eq!(ids(&range_plain), vec![1, 2]);
    assert_eq!(missing_reasons(&range_plain), vec![(2, MissingReason::NotYet)]);
    let range_after = timeline.select_for_deadline(T_DUE, &range, T_DUE + 20_000);
    assert_eq!(ids(&range_after), vec![1, 2, 3], "anchor bound holds after the deadline");

    // `latest` ignores the anchor: it is bounded by now only.
    let latest = timeline_feed(Window::Latest {
        count: 2,
        max_age_ms: 1_000,
    });
    let latest_before = timeline.select_for_deadline(T_DUE, &latest, T_DUE - 40_000);
    assert_eq!(ids(&latest_before), vec![2, 3], "two newest frames at or before now");
    assert_eq!(latest_before.bound_us, T_DUE - 40_000);
    assert_eq!(latest_before.anchor_us, T_DUE);
    let latest_after = timeline.select_for_deadline(T_DUE, &latest, T_DUE + 20_000);
    assert_eq!(ids(&latest_after), vec![3, 4], "now is past the anchor: the +10 ms frame counts");
    assert_eq!(latest_after.bound_us, T_DUE + 20_000);
    assert_eq!(
        latest_after.samples.iter().map(|s| s.position).collect::<Vec<_>>(),
        vec![Position::Latest { slot: 1 }, Position::Latest { slot: 0 }],
        "samples are listed oldest first; slot 0 is the newest frame"
    );
    assert_eq!(latest_after.samples[0].frame.map(|f| f.id), Some(3));
    assert_eq!(latest_after.samples[1].frame.map(|f| f.id), Some(4));
    // The prepared sampler uses the same latest rule.
    let latest_prepared = timeline.select_prepared(&latest, T_DUE, T_DUE - 40_000);
    assert_eq!(ids(&latest_prepared), vec![2, 3]);
}

#[test]
fn timeline_missing_reasons_distinguish_gap_not_yet_scene_change_and_retention() {
    let roi = area_roi();
    let preroll = timeline_feed(Window::PrerollMs {
        preroll_ms: 200,
        fps: 10.0,
    });

    // Empty timeline: a future instant is NotYet before its deadline, NoFrame
    // once it has arrived and the current scene never had this geometry.
    let mut empty = Timeline::new(1 << 20, 10_000_000);
    let future = empty.select_prepared(&preroll, T_DUE, T_DUE - 40_000);
    assert!(future.frames.is_empty());
    // The two instants at or before `now` have arrived and the current scene
    // has never had this geometry: NoFrame. The anchor is still in the future:
    // NotYet.
    assert_eq!(
        missing_reasons(&future),
        vec![
            (0, MissingReason::NoFrame),
            (1, MissingReason::NoFrame),
            (2, MissingReason::NotYet)
        ]
    );
    let arrived = empty.select_prepared(&preroll, T_DUE, T_DUE + 20_000);
    assert!(arrived.frames.is_empty());
    assert_eq!(
        missing_reasons(&arrived),
        vec![
            (0, MissingReason::NoFrame),
            (1, MissingReason::NoFrame),
            (2, MissingReason::NoFrame)
        ]
    );

    // One frame at T-150 ms serves T-200 ms (the earlier boundary cell). The
    // other instants have frames of this geometry in the window's storage, so
    // an arrived instant without a frame in its cell is a Gap; before the
    // deadline the anchor without a frame in tolerance is NotYet.
    let mut single = Timeline::new(1 << 20, 10_000_000);
    single.push(timeline_frame(1, T_DUE - 150_000, 1, roi));
    let before = single.select_prepared(&preroll, T_DUE, T_DUE - 40_000);
    assert_eq!(ids(&before), vec![1]);
    assert_eq!(
        missing_reasons(&before),
        vec![(1, MissingReason::Gap), (2, MissingReason::NotYet)],
        "a gap in the cell vs a future anchor without a frame"
    );
    let after = single.select_prepared(&preroll, T_DUE, T_DUE + 20_000);
    assert_eq!(ids(&after), vec![1]);
    assert_eq!(
        missing_reasons(&after),
        vec![(1, MissingReason::Gap), (2, MissingReason::Gap)],
        "once the anchor arrived without a frame in its cell it is a Gap"
    );

    // Cross-scene: the current scene is the one of the newest captured frame.
    // Older frames of scene 1 stay in the buffer until evicted or expired and
    // no window may borrow them for the new scene.
    let mut scenes = Timeline::new(1 << 20, 10_000_000);
    scenes.push(timeline_frame(1, T_DUE - 250_000, 1, roi));
    scenes.push(timeline_frame(2, T_DUE - 150_000, 1, roi));
    scenes.push(timeline_frame(3, T_DUE - 100_000, 2, roi));
    assert_eq!(scenes.scene(), Some(2));
    // at_ms(-200): the nearest frame of this geometry to T-200 is the
    // old-scene frame at T-250 (50 ms) and not the new-scene frame at T-100
    // (100 ms): the nearest frame belongs to the old scene -> SceneChanged.
    let at_old = timeline_feed(Window::AtMs { at_ms: -200 });
    let result = scenes.select_for_deadline(T_DUE, &at_old, T_DUE + 20_000);
    assert!(result.frames.is_empty(), "an old-scene frame is never borrowed: {:?}", ids(&result));
    assert_eq!(missing_reasons(&result), vec![(0, MissingReason::SceneChanged)]);
    // at_ms(-100) is served by the new-scene frame.
    let at_new = timeline_feed(Window::AtMs { at_ms: -100 });
    let result = scenes.select_for_deadline(T_DUE, &at_new, T_DUE + 20_000);
    assert_eq!(ids(&result), vec![3]);
    assert!(result.frames.iter().all(|frame| frame.scene == 2));
    // Preroll window over the old scene's cells: T-200's cell holds only old
    // scene frames (SceneChanged); T-100 is served by frame 3; the anchor's
    // cell is empty while the current scene has a frame of this geometry in
    // storage (Gap).
    let result = scenes.select_prepared(&preroll, T_DUE, T_DUE + 20_000);
    assert_eq!(ids(&result), vec![3]);
    assert_eq!(
        missing_reasons(&result),
        vec![(0, MissingReason::SceneChanged), (2, MissingReason::Gap)]
    );
    assert!(result.frames.iter().all(|frame| frame.scene == 2));

    // Retention: the window is [now - retention, now], boundaries inclusive.
    // With retention 100 ms and now T-50 ms, a frame at T-150 ms is exactly on
    // the old boundary and still selectable; one microsecond older is not.
    let mut retained = Timeline::new(1 << 20, 100_000);
    retained.push(timeline_frame(1, T_DUE - 150_000, 1, roi));
    retained.push(timeline_frame(2, T_DUE - 149_999, 1, roi));
    let at = timeline_feed(Window::AtMs { at_ms: -150 });
    let now = T_DUE - 50_000;
    let result = retained.select_for_deadline(T_DUE, &at, now);
    assert_eq!(ids(&result), vec![1], "the inclusive retention boundary is usable");
    // T-150 + 100 ms == now: retained. Look at a target whose only frame is
    // 1 us older than the boundary: expired and not selectable.
    let expired = timeline_frame(9, now - 100_001, 1, roi);
    retained.push(expired);
    let at_old = timeline_feed(Window::AtMs { at_ms: -100 });
    let result = retained.select_for_deadline(T_DUE, &at_old, now);
    // The nearest frame to T-100 (now - 50 ms) is frame 2 at T-149_999:
    // (now - 50 ms) - (now - 149_999) = 99_999 us, and it is inside retention
    // (149_999 + 100_000 >= 50_000 relative to the same base). This is only
    // about frames before retention, so assert the 1 us older frame is not
    // chosen for a target at its own instant.
    let at_expired = timeline_feed(Window::AtMs { at_ms: -150 });
    let result_for_expired = retained.select_at(&at_expired, now - 100_001, now);
    assert!(
        !ids(&result_for_expired).contains(&9),
        "a frame one microsecond before the retention window is never selected: {:?}",
        ids(&result_for_expired)
    );
    // A target earlier than now - retention is OutOfRetention even when an
    // older stored frame still exists before `expire` is called.
    let mut stale = Timeline::new(1 << 20, 100_000);
    stale.push(timeline_frame(1, T_DUE - 250_000, 1, roi));
    stale.push(timeline_frame(2, T_DUE - 150_000, 1, roi));
    stale.push(timeline_frame(3, T_DUE - 20_000, 1, roi));
    let now = T_DUE + 10_000; // retention edge at T-90 ms
    let now_feed = TimelineFeed::new(
        "f",
        TimelineScale::Device,
        Window::RangeMs {
            range_ms: [-300, 0],
            fps: 10.0,
        },
    )
    .with_roi(roi);
    let result = stale.select_for_deadline(T_DUE, &now_feed, now);
    // Targets: T-300 ms and T-200 ms are before T-90 ms; T-100 ms is before
    // T-90 ms too (OutOfRetention); the anchor T is served by frame 3 at
    // T-20 ms.
    let reasons = missing_reasons(&result);
    assert_eq!(reasons[0], (0, MissingReason::OutOfRetention));
    assert_eq!(reasons[1], (1, MissingReason::OutOfRetention));
    assert_eq!(reasons[2], (2, MissingReason::OutOfRetention));
    assert_eq!(ids(&result), vec![3], "the anchor is served by the retained frame");

    // After expire(now), frames older than the retention window are removed
    // and the stats shrink; a geometry with no frame at all is NoFrame.
    let removed = stale.expire(now);
    assert_eq!(removed, vec![1, 2], "only the frames outside retention expire");
    assert_eq!(stale.stats().frames, 1);
    let none = stale.select_for_deadline(T_DUE, &timeline_feed(Window::AtMs { at_ms: -500 }), now);
    assert!(none.frames.is_empty());
}

#[test]
fn timeline_budget_truncates_to_the_newest_frames_and_labels_the_dropped_positions() {
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    let roi = area_roi();
    let instants = [T_DUE - 300_000, T_DUE - 200_000, T_DUE - 100_000, T_DUE];
    for (index, at) in instants.iter().enumerate() {
        timeline.push(timeline_frame(index as u64 + 1, *at, 1, roi));
    }
    let window = Window::RangeMs {
        range_ms: [-300, 0],
        fps: 10.0,
    };
    let frame_bytes = (VIEW_W * VIEW_H * 4) as u64;

    // max_frames = 2 keeps the two newest frames; the two oldest positions
    // are reported as missing with reason Budget and the selection is marked
    // truncated. A dropped position has no frame.
    let feed = timeline_feed(window).with_budget(Some(2), None);
    let selection = timeline.select_for_deadline(T_DUE, &feed, T_DUE);
    assert_eq!(ids(&selection), vec![3, 4]);
    assert!(selection.truncated);
    assert_eq!(
        missing_reasons(&selection),
        vec![(0, MissingReason::Budget), (1, MissingReason::Budget)]
    );
    assert_eq!(selection.samples[0].frame.map(|f| f.id), None);
    assert_eq!(selection.samples[1].frame.map(|f| f.id), None);
    assert_eq!(selection.samples[2].frame.map(|f| f.id), Some(3));
    assert_eq!(selection.samples[3].frame.map(|f| f.id), Some(4));
    assert_eq!(selection.bytes, (2 * frame_bytes) as usize);

    // max_bytes = two frames keeps the two newest as well.
    let feed = timeline_feed(window).with_budget(None, Some(2 * frame_bytes));
    let selection = timeline.select_for_deadline(T_DUE, &feed, T_DUE);
    assert_eq!(ids(&selection), vec![3, 4]);
    assert!(selection.truncated);
    assert_eq!(
        missing_reasons(&selection),
        vec![(0, MissingReason::Budget), (1, MissingReason::Budget)]
    );

    // max_bytes = one frame keeps only the newest.
    let feed = timeline_feed(window).with_budget(None, Some(frame_bytes));
    let selection = timeline.select_for_deadline(T_DUE, &feed, T_DUE);
    assert_eq!(ids(&selection), vec![4]);
    assert!(selection.truncated);
    assert_eq!(
        missing_reasons(&selection),
        vec![
            (0, MissingReason::Budget),
            (1, MissingReason::Budget),
            (2, MissingReason::Budget)
        ]
    );
    assert_eq!(selection.bytes, frame_bytes as usize);

    // Enough budget leaves the selection untouched.
    let feed = timeline_feed(window).with_budget(Some(4), Some(4 * frame_bytes));
    let selection = timeline.select_for_deadline(T_DUE, &feed, T_DUE);
    assert_eq!(ids(&selection), vec![1, 2, 3, 4]);
    assert!(!selection.truncated);
    assert!(selection.missing.is_empty());
}

// ---------------------------------------------------------------------------
// Scope 3: missing frames, geometry unknown, late captures
// ---------------------------------------------------------------------------

#[test]
fn a_capture_that_starts_after_the_deadline_is_rejected_and_recaptured_once() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    // The capture of the deadline instant (the third capture, sent 50 ms
    // early) reports that sampling started 5 ms after the deadline and its
    // reply is held until the host has passed the deadline.
    let mut plan = DevPlan::default();
    plan.started = vec![due - 250 * MS, due - 150 * MS, due + 5 * MS];
    plan.held_captures = vec![3];
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let mut config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    // The Trigger keeps firing after the deadline so that the late instant
    // can be captured again once.
    config.limits.max_fires = None;
    config.lifecycle.renew_mode = RenewMode::Auto;
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), Some(due));

    // The first two captures arrive before the deadline; the third is held.
    fx.step_until(due - 10 * MS);
    assert_eq!(fx.dev.captures(), 3, "three captures requested, the third held");

    // The round fires at the deadline without a prepared block: a timed
    // pre-roll window degrades to text and says that the feed has no frame.
    // The held instant is reported missing, never invented.
    fx.step_until(due + 20 * MS);
    assert_eq!(fx.transport.requests().len(), 1, "the deadline round is sent degraded");
    let degraded = &fx.transport.requests()[0];
    assert!(content_images(degraded).is_empty(), "no image invented for the deadline round");
    assert!(
        content_texts(degraded)
            .iter()
            .any(|text| text.contains("feed 1") && text.contains("no frame")),
        "the degraded request says which feed is short: {:?}",
        content_texts(degraded)
    );
    assert_eq!(fx.dev.captures(), 3, "no remedial capture before the late reply arrives");

    // The late reply arrives after the deadline: sampling started at
    // due + 5 ms, which is after the anchor.
    fx.dev.release_held();
    let block = fx.wait_block(due, 400).unwrap_or_else(|| {
        panic!(
            "the block is built from the frames that did arrive; now={}, captures={}, prepared={:?}, events={:?}",
            fx.clock.now(),
            fx.dev.captures(),
            fx.host.preroll().prepared(),
            fx.host
                .bus()
                .snapshot(0)
                .iter()
                .map(|event| format!("{} {}", event.kind.as_str(), event.data))
                .collect::<Vec<_>>()
        )
    });
    assert_eq!(
        fx.dev.captures(),
        4,
        "the late instant was captured again exactly once"
    );
    // The block never carries a frame captured after its deadline.
    assert_eq!(block.frames.len(), 2, "the two pre-deadline instants only");
    assert_eq!(
        block.missing.len(),
        1,
        "the deadline instant is reported, not silently gapped: {:?}",
        block.missing
    );
    assert_eq!(block.missing[0].1, "LateCapture");
    assert!(
        !block.missing.iter().any(|(_, reason)| reason == "Gap"),
        "the missing reason is the host's LateCapture, not the kernel's Gap"
    );
    let timeline: Vec<StoredFrame> = fx.host.preroll().timeline().frames().cloned().collect();
    for id in &block.frames {
        let frame = timeline
            .iter()
            .find(|frame| frame.id == *id)
            .unwrap_or_else(|| panic!("frame {id} is stored"));
        assert!(frame.captured_us <= due, "block frame {} captured after due", frame.captured_us);
    }
    // The late frame and the remedial frame stay in the timeline for the next
    // round; neither is in the block.
    let late: Vec<&StoredFrame> = timeline
        .iter()
        .filter(|frame| frame.captured_us > due)
        .collect();
    assert_eq!(late.len(), 2, "the late and the remedial frame are kept for the next round");
    for frame in &late {
        assert!(!block.frames.contains(&frame.id), "late frame {} must not be in the block", frame.id);
    }
    // Two reports with the parsed remedies: first "captured again", then
    // "kept for the next round" (the remedial capture also started late).
    let late_events: Vec<Value> = fx
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter(|event| event.data["reason"] == "capture started after the deadline")
        .map(|event| event.data)
        .collect();
    assert_eq!(late_events.len(), 2, "{late_events:?}");
    assert_eq!(late_events[0]["instant_us"], json!(due));
    assert_eq!(late_events[0]["remedy"], "captured again for the deadline");
    assert_eq!(late_events[1]["instant_us"], json!(due));
    assert_eq!(late_events[1]["remedy"], "kept for the next round");
    assert!(fx.events(EventKind::FrameCaptured).len() >= 4);
}

#[test]
fn unknown_geometry_frames_are_not_handed_to_a_round_that_expects_a_region() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    // The device reports no geometry for any capture.
    let plan = DevPlan {
        geometry: GeometryMode::None,
        ..DevPlan::default()
    };
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);

    let block = fx.wait_block(due, 500).expect("a prepared block of unknown geometry");
    assert!(fx.clock.now() < due);
    assert_eq!(block.geometry, None, "the device's missing report is not replaced by a guess");
    assert_eq!(block.dpr, None);
    assert_eq!(block.scale, None);
    assert_eq!(block.frames.len(), 3);
    assert_eq!(block.images.len(), 1);
    assert!(
        fx.host.preroll().ready_stats().blocks == 0,
        "a block without a reported geometry never enters the ready store"
    );

    // A request that names a region refuses the unknown-geometry block, says
    // why, and leaves the block in place.
    let refused = fx.take(&block_request(
        handle,
        due,
        "1",
        Some(viewport_roi()),
        false,
    ));
    assert!(refused.is_none(), "an unknown-geometry block never serves a region request");
    assert!(
        fx.events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == "geometry unknown"),
        "the refusal names the reason: {:?}",
        event_json(&fx.events(EventKind::FrameMissing))
    );
    assert_eq!(fx.host.preroll().prepared().len(), 1, "the refused block stays for a caller that accepts it");

    // The model round asks for its feed's region: it degrades to the text and
    // reports the feed as short. No image is invented from the unknown frame.
    assert!(fx.fire_round(due, 300), "the degraded round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(content_images(&requests[0]).is_empty());
    assert!(
        content_texts(&requests[0])
            .iter()
            .any(|text| text.contains("feed 1") && text.contains("no frame")),
        "{:?}",
        content_texts(&requests[0])
    );
    assert!(!fx.events(EventKind::FrameMissing).is_empty());
    assert_eq!(fx.events(EventKind::RoundAborted).len(), 0);

}

#[test]
fn allow_unknown_geometry_accepts_a_block_without_a_reported_region() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let plan = DevPlan {
        geometry: GeometryMode::None,
        ..DevPlan::default()
    };
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);
    let _block = fx.wait_block(due, 500).expect("a prepared block of unknown geometry");
    assert!(fx.clock.now() < due);
    // Without the flag the request is refused with the reason and the block
    // stays; with the flag the same request takes the block, geometry None.
    assert!(
        fx.take(&block_request(handle, due, "1", Some(viewport_roi()), false))
            .is_none()
    );
    assert_eq!(fx.host.preroll().prepared().len(), 1);
    let accepted = fx
        .take(&block_request(handle, due, "1", Some(viewport_roi()), true))
        .expect("allow_unknown_geometry lets the caller take the block");
    assert_eq!(accepted.geometry, None);
    assert_eq!(accepted.frames.len(), 3);
    assert_eq!(accepted.images.len(), 1);
    assert!(fx.host.preroll().prepared().is_empty());
    // The round that fires now has no prepared block and degrades to text.
    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(content_images(&requests[0]).is_empty());
}

#[test]
fn a_failed_capture_reply_never_settles_its_instant_and_starves_the_block() {
    // A capture reply with `ResponseBody::Failed` is a protocol-valid answer.
    // The pre-roll slot keeps waiting for a reply that will never come, so no
    // block is ever built from the frames that did arrive and the failure is
    // never reported as a missing frame.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let plan = DevPlan {
        failed_captures: vec![2],
        ..DevPlan::default()
    };
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);
    fx.step_until(due + 20 * MS);
    let _ = fx.settle(200);

    let captured: Vec<u64> = fx
        .host
        .preroll()
        .timeline()
        .frames()
        .map(|frame| frame.captured_us)
        .collect();
    assert_eq!(
        captured.len(),
        2,
        "two of the three captures arrived; the failed one is index 2"
    );
    let report_mentions_failure = fx
        .events(EventKind::FrameMissing)
        .iter()
        .chain(fx.events(EventKind::FrameDropped).iter())
        .any(|event| {
            let data = event.data.to_string();
            data.contains("capture") || data.contains("failed") || data.contains("NoFrame")
        });
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        content_images(&requests[0]).len(),
        1,
        "a failed capture reply must settle its instant as missing so that the block can be built \
         from the frames that did arrive; timeline={captured:?}, frame.missing={:?}, \
         frame.dropped={:?}, report_mentions_failure={report_mentions_failure}",
        event_json(&fx.events(EventKind::FrameMissing)),
        event_json(&fx.events(EventKind::FrameDropped)),
    );
    // The report the model request was built from shows a partial window, not
    // a silent gap: 2 of 3 positions filled, with the device's reason.
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(2), "{media}");
    assert_eq!(media["complete"], json!(false), "{media}");
    assert_eq!(media["missing"], json!(1), "{media}");
    assert!(
        fx.events(EventKind::FrameMissing).iter().any(|event| {
            event.data["reason"] == json!("capture failed")
                && event.data["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("scripted capture failed"))
        }),
        "the failure is reported with the device's reason: {:?}",
        event_json(&fx.events(EventKind::FrameMissing)),
    );
}

#[test]
fn a_lost_capture_reply_starves_the_block_until_it_is_reported() {
    // Same failure mode when the reply is lost entirely: the slot's ticket is
    // never cleared, so the deadline passes with no prepared block, no
    // missing instant and no report.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let plan = DevPlan {
        dropped_captures: vec![2],
        ..DevPlan::default()
    };
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    // W4: the host settles a lost capture reply after a bounded grace
    // (one second here), so a block built from the arrived frames is expected.
    fx.step_until(due + 1_100 * MS);
    let _ = fx.settle(200);

    // W4: the lost reply must not starve the window or disappear silently.
    // The bounded reply grace emits the timeout; a one-shot Trigger that has
    // already retired cannot start a new encode (VIEW is checked again), so
    // the timeout event, not a late block, is the observable result here.
    assert!(
        fx.events(EventKind::FrameMissing).iter().any(|event| {
            event.data["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("capture reply timed out"))
                && event.data["instant_us"] == json!(due - 100 * MS)
        }),
        "the lost capture reply is reported as a timeout: {:?}",
        event_json(&fx.events(EventKind::FrameMissing)),
    );
    assert_eq!(fx.host.preroll().submitted(), 0, "no encode starts for a retired reader");
    assert!(fx.host.preroll().prepared().is_empty());
    fx.step();
    assert_eq!(fx.host.preroll().planned(), 0, "no slot stays pending after the timeout");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1, "the deadline round degraded to text");
    assert!(content_images(&requests[0]).is_empty());
}

// ---------------------------------------------------------------------------
// Scope 2/6: feed budgets at the host
// ---------------------------------------------------------------------------

#[test]
fn feed_max_frames_truncates_to_the_newest_frames_and_reports_budget() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let mut feed = feed_cfg(1, preroll_window(400, 10.0), &["raw"]);
    feed.max_frames = 2;
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);

    let block = fx.wait_block(due, 500).expect("a truncated prepared block");
    assert!(fx.clock.now() < due);
    assert!(block.truncated, "the block was cut by the feed's max_frames");
    assert_eq!(block.frames.len(), 2, "the two newest frames are kept");
    assert_eq!(block.missing.len(), 3, "the three oldest instants are reported");
    assert!(
        block.missing.iter().all(|(_, reason)| reason == "Budget"),
        "the kernel reason Budget is carried into the block: {:?}",
        block.missing
    );
    let timeline: Vec<StoredFrame> = fx.host.preroll().timeline().frames().cloned().collect();
    let kept: Vec<u64> = block
        .frames
        .iter()
        .map(|id| timeline.iter().find(|frame| frame.id == *id).expect("stored").captured_us)
        .collect();
    assert_eq!(kept, vec![due - 150 * MS, due - 50 * MS], "the newest two frames");

    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let expected = block_urls(&block);
    assert_eq!(content_images(&requests[0]), expected, "the delivered image is from the kept frames");
    let selected = fx.events(EventKind::FrameSelected);
    assert_eq!(selected.len(), 1);
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["missing"], 3, "{media}");
    for report in [&selected[0].data, media] {
        assert_eq!(report["filled"], 2, "{report}");
        assert_eq!(report["planned"], 5, "each budget miss counts once: {report}");
    }
    assert_eq!((block.planned, block.filled), (5, 2));
    // The host reports that the prepared block is short of the window.
    let missing = fx.events(EventKind::FrameMissing);
    assert!(
        missing.iter().any(|event| {
            event.data["truncated"] == json!(true)
                && event.data["reason"] == "the prepared block is short of the requested window"
        }),
        "the shortened block is reported with its truncation: {:?}",
        event_json(&missing)
    );
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn feed_max_bytes_counts_each_trimmed_live_slot_once() {
    let due_ms = 11_000;
    let mut fx = Fixture::new(DevPlan::default());
    let mut feed = feed_latest(1, 3, 1_000, &["raw"]);
    // Three fresh slots, but the stored RGBA bytes fit exactly two frames.
    feed.max_bytes = 2 * u64::from(VIEW_W) * u64::from(VIEW_H) * 4;
    fx.register(0, model_trigger_cfg(due_ms, Some(1_000), vec![feed]));
    assert!(fx.fire_round(due_ms * MS, 300));
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1);
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["window"], "latest", "{media}");
    assert_eq!(media["truncated"], true, "{media}");
    assert_eq!(media["complete"], false, "{media}");
    assert_eq!(media["filled"], 2, "{media}");
    assert_eq!(media["missing"], 1, "{media}");
    assert_eq!(media["planned"], 3, "{media}");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn a_feed_whose_formats_need_more_frames_than_the_window_offers_loses_every_format() {
    // The feed asks for raw and grid in a 200 ms window at 10 fps: three
    // frames, while grid needs four (docs/ENCODINGS.md section 0.3). The
    // documented contract is that the host samples according to
    // `Encoding::min_frames()`; today the whole encode job fails with
    // TooFewFrames for grid and the raw image is lost with it.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw", "grid"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.step_until(due + 10 * MS);
    assert!(fx.fire_round(due, 300), "the round ends");

    let dropped = fx.events(EventKind::FrameDropped);
    let dropped_json = event_json(&dropped);
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1, "the round still sends the degraded request");
    let images = content_images(&requests[0]);
    assert!(
        !images.is_empty(),
        "raw (needs one frame) must not be lost because grid (needs four) cannot be \
         served; the block dropped: {dropped_json:?}; prepared left: {:?}; text: {:?}",
        fx.host.preroll().prepared(),
        content_texts(&requests[0])
    );
    assert!(
        dropped
            .iter()
            .any(|event| event.data["reason"].to_string().contains("TooFewFrames")),
        "the encode error is reported: {dropped_json:?}"
    );
    let _ = due;
}

// ---------------------------------------------------------------------------
// Scope 5: isolation and authorization
// ---------------------------------------------------------------------------

#[test]
fn two_triggers_with_different_rois_feeds_and_fps_stay_isolated() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let scene = scene_with(128, 96, 1.0);
    let mut fx = Fixture::with_scene(scene, DevPlan::default());
    let roi_a = Roi::new(0, 0, 64, 64).expect("roi a");
    let roi_b = Roi::new(64, 0, 64, 64).expect("roi b");
    let feed_a = feed_with_roi(1, (0, 0, 64, 64), preroll_window(200, 10.0), &["raw"]);
    let feed_b = feed_with_roi(1, (64, 0, 64, 64), preroll_window(300, 5.0), &["raw", "flow"]);
    let a = fx.register(0, model_trigger_cfg(due_ms, Some(1_000), vec![feed_a]));
    let b = fx.register(1, model_trigger_cfg(due_ms, Some(1_000), vec![feed_b]));
    assert_eq!(fx.host.kernel().next_due_us(a), Some(due));
    assert_eq!(fx.host.kernel().next_due_us(b), Some(due));

    assert!(
        fx.run_until(1_500, |f| {
            f.host.preroll().prepared().iter().any(|block| block.trigger == a)
                && f.host.preroll().prepared().iter().any(|block| block.trigger == b)
        }),
        "both blocks are prepared before the deadline; prepared={:?}",
        fx.host.preroll().prepared()
    );
    assert!(fx.clock.now() < due);
    let block_a = fx
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.trigger == a)
        .cloned()
        .expect("block a");
    let block_b = fx
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.trigger == b)
        .cloned()
        .expect("block b");

    assert_eq!(block_a.feed_id, "1");
    assert_eq!(block_b.feed_id, "1", "both use the same feed id");
    assert_eq!(block_a.geometry, Some(roi_a));
    assert_eq!(block_b.geometry, Some(roi_b));
    assert_eq!(block_a.formats, vec!["raw".to_owned()]);
    assert_eq!(block_b.formats, vec!["raw".to_owned(), "flow".to_owned()]);
    assert_eq!(block_a.images.len(), 1);
    assert_eq!(block_b.images.len(), 2);
    assert_eq!(block_a.frames.len(), 3, "200 ms at 10 fps");
    assert_eq!(block_b.frames.len(), 2, "300 ms at 5 fps (instants at due and due - 200 ms)");
    assert_eq!((block_a.images[0].width, block_a.images[0].height), (64, 64));
    assert_eq!((block_b.images[0].width, block_b.images[0].height), (64, 64));
    assert!(fx.clock.now() < due);

    let timeline: Vec<StoredFrame> = fx.host.preroll().timeline().frames().cloned().collect();
    for id in &block_a.frames {
        let frame = timeline.iter().find(|frame| frame.id == *id).expect("stored");
        assert_eq!(frame.geometry, roi_a, "A only ever selects frames of its own ROI");
    }
    for id in &block_b.frames {
        let frame = timeline.iter().find(|frame| frame.id == *id).expect("stored");
        assert_eq!(frame.geometry, roi_b, "B only ever selects frames of its own ROI");
    }
    // Capture requests: three for A's rectangle at 10 fps lead, two for B's.
    let captures = fx.dev.capture_requests();
    assert_eq!(captures.len(), 5);
    let asked_a = captures
        .iter()
        .filter(|request| request.roi == Some(Rect { x: 0, y: 0, width: 64, height: 64 }))
        .count();
    let asked_b = captures
        .iter()
        .filter(|request| request.roi == Some(Rect { x: 64, y: 0, width: 64, height: 64 }))
        .count();
    assert_eq!((asked_a, asked_b), (3, 2));

    let urls_a = block_urls(&block_a);
    let urls_b = block_urls(&block_b);
    assert_eq!(urls_a.len(), 1);
    assert_eq!(urls_b.len(), 2);
    assert_ne!(urls_a[0], urls_b[0]);

    assert!(fx.fire_round(due, 300), "both rounds end");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 2, "one request per Trigger");
    let mut seen_a = 0;
    let mut seen_b = 0;
    for request in &requests {
        let images = content_images(request);
        if images == urls_a {
            seen_a += 1;
        } else if images == urls_b {
            seen_b += 1;
        } else {
            panic!("a request carries images of no single block: {images:?}");
        }
        // No request mixes the two feeds.
        assert!(
            !(images.contains(&urls_a[0]) && images.iter().any(|url| urls_b.contains(url))),
            "a request mixes the two Triggers' blocks"
        );
    }
    assert_eq!((seen_a, seen_b), (1, 1));
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 2);
    assert_eq!(fx.host.image_url_calls(), 0);
    assert!(fx.host.preroll().ready_stats().hits >= 3);
}

#[test]
fn a_large_roi_frame_never_serves_a_small_roi_reader() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let scene = scene_with(128, 96, 1.0);
    let mut fx = Fixture::with_scene(scene, DevPlan::default());
    let big_roi = Roi::new(0, 0, 128, 96).expect("viewport");
    let small_roi = Roi::new(0, 0, 32, 32).expect("small roi");
    // BIG (slot 0) plans first: captures 1..=3 are its three instants.
    // SMALL (slot 1) plans next: captures 4..=6 are dropped so the timeline
    // holds only large frames; a small reader must never borrow them.
    let mut plan = DevPlan::default();
    plan.dropped_captures = vec![1, 2, 6];
    fx.dev.lock().plan = plan;
    let big = fx.register(
        0,
        model_trigger_cfg(due_ms, Some(1_000), vec![feed_cfg(3, preroll_window(200, 10.0), &["raw"])]),
    );
    let small = fx.register(
        1,
        model_trigger_cfg(
            due_ms,
            Some(1_000),
            vec![feed_with_roi(3, (0, 0, 32, 32), preroll_window(1000, 2.0), &["raw"])],
        ),
    );
    let big_block = fx.wait_block(due, 500).expect("the big block is prepared");
    assert_eq!(big_block.trigger, big);
    assert_eq!(big_block.geometry, Some(big_roi));
    assert_eq!((big_block.images[0].width, big_block.images[0].height), (128, 96));
    assert_eq!(fx.dev.capture_requests().len(), 6, "three for BIG, three for SMALL");
    assert!(
        fx.host.preroll().prepared().iter().all(|block| block.trigger != small),
        "the small reader got no block: its own captures never arrived and it cannot borrow"
    );

    // At the kernel/timeline level (the rule is exact geometry equality, see
    // docs/TIMELINE.md section 7): the small FeedSpec has no frame at all and
    // reports NoFrame; none of the large frames is ever selected for it.
    let now = fx.clock.now();
    let big_feed = timeline::FeedSpec::new(
        "3",
        timeline::Scale::Device,
        timeline::Window::PrerollMs {
            preroll_ms: 200,
            fps: 10.0,
        },
    )
    .with_roi(big_roi);
    let small_feed = timeline::FeedSpec::new(
        "3",
        timeline::Scale::Device,
        timeline::Window::PrerollMs {
            preroll_ms: 1000,
            fps: 2.0,
        },
    )
    .with_roi(small_roi);
    let big_selection = fx.host.preroll().timeline().select_prepared(&big_feed, due, now);
    assert_eq!(big_selection.frames.len(), 3);
    let small_selection = fx.host.preroll().timeline().select_prepared(&small_feed, due, now);
    assert!(
        small_selection.frames.is_empty(),
        "a small ROI feed selects no large frame: {:?}",
        small_selection.frames.iter().map(|f| (f.id, f.geometry)).collect::<Vec<_>>()
    );
    assert!(
        small_selection.missing.iter().all(|missing| {
            matches!(missing.reason, MissingReason::NoFrame | MissingReason::NotYet)
        }),
        "the small reader sees NoFrame (or NotYet before its deadline), never a large frame: {:?}",
        small_selection.missing
    );

    // The read-only observer on the same timeline: the small reader's block
    // in the observer exposes nothing outside its own region, and no block is
    // attributed to the wrong Trigger.
    let mut observer = hyperreactor_kernel::media::observer::RequestObserver::new();
    let big_block_obs = hyperreactor_kernel::media::observer::Block::from_selection(
        hyperreactor_kernel::media::observer::Source {
            trigger: big,
            version: 1,
            feed_id: "3".to_owned(),
        },
        &big_feed,
        &big_selection,
        Some(1.0),
    );
    let small_block_obs = hyperreactor_kernel::media::observer::Block::from_selection(
        hyperreactor_kernel::media::observer::Source {
            trigger: small,
            version: 1,
            feed_id: "3".to_owned(),
        },
        &small_feed,
        &small_selection,
        Some(1.0),
    );
    observer.record(big, 1, now, vec![big_block_obs]);
    observer.record(small, 1, now, vec![small_block_obs]);
    assert!(observer.mismatched().is_empty());
    assert!(
        observer.exposed_outside(small, small_roi).is_empty(),
        "the small reader was never shown a block outside its region"
    );
    assert!(observer.by_roi(small_roi).is_empty());
    let within_small = observer.by_trigger(small);
    assert!(!within_small.is_empty());
    assert!(
        within_small
            .iter()
            .all(|block| block.geometry.as_ref().is_none_or(|geometry| geometry.roi == small_roi)),
        "the small reader's observer block carries no large geometry"
    );

    // Both rounds fire: BIG carries its image, SMALL degrades to text only.
    assert!(fx.fire_round(due, 300), "both rounds end");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 2);
    let big_urls = block_urls(&big_block);
    let mut big_requests = 0;
    let mut small_requests = 0;
    for request in &requests {
        let images = content_images(request);
        if images == big_urls {
            big_requests += 1;
        } else {
            assert!(images.is_empty(), "the small reader must receive no image: {images:?}");
            small_requests += 1;
        }
    }
    assert_eq!((big_requests, small_requests), (1, 1));
}

#[test]
fn revoking_view_stops_capture_rejects_take_and_drops_the_ready_blocks() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, config);
    let block = fx.wait_block(due, 500).expect("a prepared block before the revoke");
    assert!(fx.clock.now() < due);
    assert!(fx.host.preroll().ready_stats().blocks >= 1);
    let captures_before = fx.dev.captures();

    // VIEW is revoked through the kernel.
    assert!(fx.host.kernel_mut().revoke(None, handle, Rights::VIEW, |_, _, _| true));
    assert!(!fx.host.kernel().permits(handle, Rights::VIEW));
    fx.step();
    fx.step();

    assert_eq!(
        fx.host.preroll().ready_stats().blocks,
        0,
        "a reader that lost VIEW keeps no ready block: {:?}",
        fx.host.preroll().ready_stats()
    );

    // The prepared block is refused with the parsed reason and stays until
    // the retention window ends; it is never delivered.
    let refused = fx.take(&block_request(handle, due, "1", Some(viewport_roi()), false));
    assert!(refused.is_none(), "take refuses a reader without VIEW");
    assert!(
        fx.events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == "view revoked"),
        "take reports view revoked: {:?}",
        event_json(&fx.events(EventKind::FrameMissing))
    );

    // Across the deadline: no capture is made and nothing is encoded; the
    // round that fires has no image (its prepared block is refused by `take`)
    // and degrades to the text-only request. The refused block stays until
    // its retention window ends.
    fx.step_until(due + 10 * MS);
    assert!(fx.settle(300), "nothing stays in flight");
    assert_eq!(
        fx.dev.captures(),
        captures_before,
        "a reader without VIEW is not captured for"
    );
    assert_eq!(
        fx.host.preroll().submitted(),
        1,
        "nothing was submitted for encoding after the revoke"
    );
    assert_eq!(
        fx.transport.requests().len(),
        0,
        "no model request is assembled for a reader that lost VIEW; events={:?}",
        fx.host
            .bus()
            .snapshot(0)
            .iter()
            .map(|event| format!("{} {}", event.kind.as_str(), event.data))
            .collect::<Vec<_>>()
    );
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 0);
    assert_eq!(fx.events(EventKind::RoundAborted).len(), 1);
    assert_eq!(fx.events(EventKind::RoundStarted).len(), 1);
    assert_eq!(
        fx.host
            .preroll()
            .prepared()
            .iter()
            .filter(|prepared| prepared.trigger == handle && prepared.deadline_us == due)
            .count(),
        1,
        "the refused block stays until its retention window ends: {:?}",
        fx.host.preroll().prepared()
    );
    assert_eq!(
        fx.events(EventKind::FrameCaptured).len(),
        3,
        "no frame captured after the revoke"
    );
}

#[test]
fn one_stored_frame_serves_two_feeds_and_is_counted_once() {
    // One frame serves two different feed specifications (two windows, two
    // feed ids); the timeline stores and counts it once. Decode counts are
    // not observable through any counter (recorded as a gap in the report).
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    let roi = area_roi();
    timeline.push(timeline_frame(1, T_DUE - 50_000, 1, roi));
    let a = timeline_feed(Window::PrerollMs {
        preroll_ms: 200,
        fps: 10.0,
    });
    let mut b = timeline_feed(Window::Latest {
        count: 2,
        max_age_ms: 1_000,
    });
    b.id = "other".to_owned();
    let sa = timeline.select_prepared(&a, T_DUE, T_DUE);
    let sb = timeline.select(&b, T_DUE);
    assert_eq!(ids(&sa), vec![1]);
    assert_eq!(ids(&sb), vec![1]);
    assert!(std::ptr::eq(sa.frames[0], sb.frames[0]), "both selections share the same stored frame");
    assert_eq!(timeline.stats().frames, 1);
    assert_eq!(timeline.stats().bytes, (VIEW_W * VIEW_H * 4) as usize);
    assert_eq!(sa.bytes, sb.bytes, "each selection counts the frame once");
}

// ---------------------------------------------------------------------------
// Scope 6: budgets and clean-up
// ---------------------------------------------------------------------------

#[test]
fn capture_budget_drops_the_oldest_unpinned_image_and_says_so() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw", "flow"]);
    let mut config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    config.capture.budget.max_images = Some(1);
    let handle = fx.register(0, config);
    let block = fx.wait_block(due, 500).expect("a prepared block with two images");
    assert_eq!(block.images.len(), 2);
    let urls = block_urls(&block);
    assert_eq!(urls.len(), 2);

    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let images = content_images(&requests[0]);
    assert_eq!(images.len(), 1, "the capture budget of one image holds");
    assert_eq!(
        images[0], urls[1],
        "the oldest unpinned image (raw) is dropped; the newer flow image stays"
    );
    // W4.6: the annotation note is bound to its image. Dropping the raw image
    // removes its note with it; the flow image keeps exactly one note.
    let content = stable_user_content(&requests[0]);
    assert_no_volatile_markers_in_stable(&content);
    let _clock = assert_clock_notice_tail(&requests[0]);
    let kinds: Vec<&str> = content
        .iter()
        .filter_map(|part| part["type"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["input_text", "input_image", "input_text"],
        "only the surviving image keeps its own annotation note (volatile clock removed): {content:?}"
    );
    let note = content[2]["text"].as_str().expect("flow's annotation note");
    assert!(note.contains("kind=base"), "{note}");
    assert!(
        !note.contains("raw copy of"),
        "the dropped raw image's annotations are not left behind: {}",
        note.replace('\n', " | ")
    );
    let assembled = fx.events(EventKind::RoundAssembled);
    assert_eq!(assembled.len(), 1);
    let degraded: Vec<String> = assembled[0].data["degraded"]
        .as_array()
        .map(|values| values.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    assert!(
        degraded
            .iter()
            .any(|reason| reason.contains("capture budget dropped 1 oldest unpinned image")),
        "the dropped image is reported in round.assembled: {degraded:?}"
    );
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
    assert_volatile_notices_not_in_archive(&mut fx, handle);
}

#[test]
fn ready_block_over_capacity_is_rejected_silently_and_encoded_on_the_host_thread() {
    // READY-BLOCKS.md 7.6/7.8: an OverCapacity block must be reported as
    // `frame.dropped` (with the byte count and the bound) and go through a
    // separate bounded encode queue. Today the rejection shows only in
    // `ready_stats().rejected`; no event is emitted and the host thread
    // encodes synchronously on delivery.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let scene = scene_with(8, 8, 1.0);
    // The pre-roll store and the timeline share `preroll.capacity_bytes`: 512
    // bytes hold the two 8x8 raw frames (256 bytes each) but no ready block
    // (its URL alone is larger).
    let mut fx = Fixture::with_scene_tune(scene, DevPlan::default(), |config| {
        config.preroll.capacity_bytes = 512;
    });
    let feed = feed_cfg(1, preroll_window(100, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    let block = fx.wait_block(due, 500).expect("a prepared block even when the store rejects it");
    assert_eq!(block.frames.len(), 2, "two 8x8 frames fit the 512-byte timeline");
    assert_eq!(fx.host.preroll().timeline().frames().count(), 2);
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.blocks, 0, "no ready block fits the 512-byte store: {stats:?}");
    assert!(stats.rejected >= 1, "the store rejected the over-capacity block: {stats:?}");

    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let images = content_images(&requests[0]);
    assert_eq!(images.len(), 1, "the block is still delivered");
    assert_eq!(images[0], block_urls(&block)[0]);
    assert_eq!(
        fx.host.image_url_calls(),
        1,
        "the host thread encoded the block synchronously as the fallback"
    );
    let dropped = fx.events(EventKind::FrameDropped);
    let reported = dropped.iter().any(|event| {
        let reason = event.data["reason"].to_string().to_lowercase();
        reason.contains("capacity") || reason.contains("bytes") || reason.contains("ready")
    });
    assert!(
        reported,
        "READY-BLOCKS.md 7.6 requires an OverCapacity rejection to emit frame.dropped with the bytes \
         and the bound; frame.dropped events: {:?}",
        event_json(&dropped)
    );
}

#[test]
fn retention_expiry_clears_frames_ready_blocks_and_prepared_blocks() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.wait_block(due, 500).expect("a prepared block before the deadline");
    assert_eq!(fx.host.preroll().timeline().frames().count(), 3);
    assert!(fx.host.preroll().ready_stats().blocks >= 1);
    assert_eq!(fx.host.preroll().prepared().len(), 1);

    // The deadline round takes the prepared block and commits; the ready
    // entry it came from stays in the store until the retention window ends.
    assert!(fx.fire_round(due, 300), "the round ends");
    assert_eq!(fx.transport.requests().len(), 1);
    assert!(fx.host.preroll().prepared().is_empty(), "the round consumed the prepared block");
    let stats = fx.host.preroll().ready_stats();
    assert!(stats.blocks >= 1, "the ready entry is still stored: {stats:?}");
    assert!(stats.hits >= 1, "the round read it from the store: {stats:?}");
    assert!(fx.host.preroll().timeline().frames().count() >= 3);

    // Move past the retention window: the next step collects the ready entry,
    // the stored frames and the old slots; the byte counters fall back to 0.
    let retention = fx.host.config().preroll.retention_us;
    fx.clock.set(due + retention + 20 * MS);
    fx.step();
    assert!(fx.host.preroll().prepared().is_empty());
    assert_eq!(fx.host.preroll().timeline().frames().count(), 0, "frames outside retention expire");
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.blocks, 0, "ready blocks expire with the prepared blocks: {stats:?}");
    assert_eq!(stats.bytes, 0, "the ready store releases the payload bytes: {stats:?}");
    assert_eq!(fx.host.preroll().timeline().stats().bytes, 0);
    assert_eq!(fx.host.preroll().planned(), 0, "past slots are collected");
}

#[test]
fn scene_change_drops_prepared_and_ready_blocks_and_says_so() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(400, 5.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(3_000), vec![feed]);
    let _handle = fx.register(0, config);
    let block = fx.wait_block(due, 700).expect("a prepared block");
    assert_eq!(block.frames.len(), 3);
    assert!(fx.host.preroll().ready_stats().blocks >= 1);

    // The device reports a scene event that advances the epoch: a new scene
    // generation invalidates the blocks of the old one.
    fx.dev.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/other"}),
    }));
    assert!(
        fx.run_until(300, |f| f.host.scene().epoch == 2),
        "the host observed the new scene"
    );
    fx.step();
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.blocks, 0, "ready blocks of the old scene are dropped: {stats:?}");
    assert_eq!(stats.bytes, 0);
    assert!(
        fx.host.preroll().prepared().is_empty(),
        "prepared blocks of the old scene are dropped"
    );
    assert!(
        fx.events(EventKind::FrameDropped)
            .iter()
            .any(|event| event.data["reason"] == "scene changed"),
        "the drop is reported: {:?}",
        event_json(&fx.events(EventKind::FrameDropped))
    );
    let _ = due;
}

#[test]
fn a_config_version_change_drops_old_ready_blocks() {
    // docs/READY-BLOCKS.md 7.5 (regression for V-8): a configuration version
    // change must drop the ready blocks of the old version. The old test used
    // total ready blocks == 0 after two steps as a proxy for that deletion.
    // A fresh-reply tiny block may now legitimately become prepared in time,
    // so the store can already hold up to the two current-version raw+flow
    // blocks. Check that the old raw block was actually invalidated instead,
    // and if anything is ready, that it is the new version's complete block.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let planned = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, planned.clone());
    let _block = fx
        .wait_block(due, 500)
        .expect("a version-1 block before the deadline");
    let before = fx.host.preroll().ready_stats();
    assert_eq!(before.blocks, 1, "version 1 asked for exactly one raw ready block");
    assert_eq!(before.planned_blocks, 1);
    assert_eq!(before.invalidated, 0);

    // Replace the configuration with a new version whose feed requests a
    // different format before the deadline.
    let mut next = planned;
    next.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    fx.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(next),
            ConfigVersion::new(2).expect("a newer version"),
            fx.clock.now(),
        )
        .expect("the config replaces");
    fx.step();
    fx.step();
    assert_eq!(
        fx.host.kernel().state(handle).map(|state| state.version().get()),
        Some(2)
    );
    assert!(
        fx.events(EventKind::TriggerConfigChanged)
            .iter()
            .any(|event| event.data["version"] == json!(2)),
        "the version change is observable"
    );
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(
        stats.invalidated.saturating_sub(before.invalidated),
        1,
        "the version change must drop the single old-version raw ready block; before={before:?} after={stats:?}"
    );
    assert_eq!(stats.latest_blocks, 0, "the old raw block was planned-ready, not latest: {stats:?}");
    assert_eq!(stats.planned_blocks, stats.blocks, "all remaining ready blocks are current planned blocks: {stats:?}");
    assert!(stats.blocks <= 2, "version 2 requested only raw+flow, so at most two current ready blocks may exist: {stats:?}");
    if stats.blocks > 0 {
        let preroll = fx.host.preroll();
        let current = preroll
            .prepared()
            .iter()
            .find(|block| block.trigger == handle && block.version == 2 && block.deadline_us == due && block.feed_id == "1")
            .expect("ready entries exist only after a current version-2 block was prepared");
        assert_eq!(current.formats, vec!["raw".to_owned(), "flow".to_owned()]);
        assert_eq!(current.images.len(), 2, "both current-version formats were really encoded");
        assert!(current.complete, "the early current-version block has every planned frame: {current:?}");
        assert!(fx.events(EventKind::FrameSelected).iter().any(|event| {
            event.data["version"] == json!(2)
                && event.data["deadline_us"] == json!(due)
                && event.data["complete"] == json!(true)
        }), "a prepared early block must have been selected for version 2, never for version 1");
    }
    // A version-2 round taking this window cannot match the stale version-1
    // prepared entry (take requires block.version == request.version); the next
    // regression, a_version_2_round_never_receives_a_version_1_image, checks
    // the delivered payload URLs against the old and new blocks directly.
}

#[test]
fn a_version_2_round_never_receives_a_version_1_image() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let planned = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, planned.clone());
    let block = fx
        .wait_block(due, 500)
        .expect("a version-1 block before the deadline");
    assert_eq!(block.version, 1);

    let mut next = planned;
    next.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    fx.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(next),
            ConfigVersion::new(2).expect("a newer version"),
            fx.clock.now(),
        )
        .expect("the config replaces");
    fx.step();
    fx.step();

    // The round that fires at the deadline belongs to version 2. The version-1
    // image must never reach it (it either gets its own version-2 block or
    // degrades to text).
    fx.step_until(due + 10 * MS);
    assert!(fx.settle(300), "the version-2 round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let images = content_images(&requests[0]);
    let old_urls = block_urls(&block);
    assert!(
        images.iter().all(|url| !old_urls.contains(url)),
        "the version-1 image never reaches the version-2 round: {images:?}"
    );
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn an_emergency_stop_drops_ready_and_prepared_blocks_and_stops_capture() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.wait_block(due, 500).expect("a prepared block before the stop");
    assert!(fx.host.preroll().ready_stats().blocks >= 1);
    let captures = fx.dev.captures();

    fx.host.estop("manual stop");
    assert!(fx.events(EventKind::Estop).len() == 1);
    assert_eq!(fx.dev.estops(), vec!["manual stop".to_owned()]);
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.blocks, 0, "estop clears the ready store: {stats:?}");
    assert_eq!(stats.bytes, 0);
    assert!(fx.host.preroll().prepared().is_empty(), "estop clears prepared blocks");
    assert_eq!(fx.host.preroll().planned(), 0, "estop clears the planned instants");

    // Steps after the stop only settle: no capture, no frame published, no
    // round, no image.
    let latest_before = fx.host.frames().latest().map(|frame| frame.id);
    let events_before = fx.host.bus().snapshot(0).len();
    for _ in 0..20 {
        fx.step();
    }
    assert_eq!(fx.dev.captures(), captures, "no capture after the stop");
    assert_eq!(fx.host.preroll().planned(), 0);
    assert!(fx.host.preroll().prepared().is_empty());
    assert_eq!(fx.host.frames().latest().map(|frame| frame.id), latest_before);
    assert_eq!(fx.transport.requests().len(), 0, "no model request after the stop");
    // Only the estop event itself was emitted at the stop; later steps add no
    // round events.
    let new_kinds: Vec<EventKind> = fx
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .skip(events_before)
        .map(|event| event.kind)
        .filter(|kind| matches!(kind, EventKind::RoundStarted | EventKind::RoundAssembled | EventKind::FrameCaptured))
        .collect();
    assert!(new_kinds.is_empty(), "steps after an estop only settle: {new_kinds:?}");
}

#[test]
fn after_a_round_commits_the_taken_block_is_gone_and_a_later_round_reprepares() {
    let first_ms = 11_000;
    let first_due = first_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    // Two periodic slots at the same period, max_fires 2.
    let mut config = model_trigger_cfg(first_ms, Some(1_000), vec![feed_cfg(1, preroll_window(200, 10.0), &["raw"])]);
    config.limits.max_fires = Some(2);
    config.lifecycle.renew_mode = RenewMode::Auto;
    let _handle = fx.register(0, config);
    let first_block = fx.wait_block(first_due, 500).expect("the first block");
    assert_eq!(first_block.deadline_us, first_due);
    assert!(fx.settle_at(first_due, 300), "the first round commits");
    assert!(fx.host.preroll().prepared().is_empty(), "the first block was taken");
    let stats_after_first = fx.host.preroll().ready_stats();
    assert!(stats_after_first.blocks >= 1, "the ready entry outlives the taken prepared block");
    assert_eq!(stats_after_first.hits, 1, "the first round hit its ready entry");
    assert_eq!(fx.host.image_url_calls(), 0);

    // The second deadline prepares its own block from its own frames; it
    // never reuses the first frame set, and the request carries the new one.
    let second_due = first_due + 1_000 * MS;
    let second_block = fx.run_until(1_500, |f| {
        f.host
            .preroll()
            .prepared()
            .iter()
            .any(|block| block.deadline_us == second_due)
    });
    assert!(second_block, "the second block is prepared before its deadline");
    let second_block = fx
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.deadline_us == second_due)
        .cloned()
        .expect("the second block");
    assert_ne!(second_block.frames, first_block.frames, "a new frame set per window");
    assert!(fx.settle_at(second_due, 300), "the second round commits");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 2);
    let first_urls = block_urls(&first_block);
    let second_urls = block_urls(&second_block);
    assert_eq!(content_images(&requests[0]), first_urls);
    assert_eq!(content_images(&requests[1]), second_urls);
    assert_ne!(content_images(&requests[0]), content_images(&requests[1]));
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.hits, 2, "each round hit its own ready entry");
    assert_eq!(fx.host.image_url_calls(), 0);
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 2);
}

// ---------------------------------------------------------------------------
// Gap records: event rounds, non-preroll windows and the encode fallback
// ---------------------------------------------------------------------------

#[test]
fn an_event_triggered_round_samples_history_without_a_deadline() {
    // W4.2 (was gap G-1): a condition/external/signal source has no
    // next_due. A continuous sampling stream still fills the shared timeline,
    // and the event round samples its window at the firing instant.
    let mut fx = Fixture::new(DevPlan::default());
    let mut feed = feed_cfg(2, FeedWindow::default(), &["raw"]);
    feed.window.range_ms = Some([-200, 0]);
    feed.window.fps = Some(10.0);
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "*".to_owned(),
    });
    config.source.at_ms = None;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = Some(1);
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), None, "an external trigger has no deadline");
    fx.step_until(NOW + 220 * MS);
    assert!(
        fx.dev.captures() >= 2,
        "the shared timeline is fed without a deadline: {} captures",
        fx.dev.captures()
    );
    let event_at = fx.clock.now();
    let started = fx.host.deliver(hyperreactor_kernel::triggers::Event::External, event_at);
    assert_eq!(started, 1);
    assert!(fx.settle(300), "the event round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1, "the event round carries its history image");
    let assembled = fx.events(EventKind::RoundAssembled);
    assert_eq!(assembled.len(), 1);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["window"], json!("range_ms"));
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(3), "{media}");
    assert_eq!(media["unique"], json!(3), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    assert_eq!(media["anchor_us"], json!(event_at));
    let offsets: Vec<i64> = media["frame_offsets_us"]
        .as_array()
        .expect("offsets")
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(offsets.len(), 3);
    for (offset, target) in offsets.iter().zip([-200_000i64, -100_000, 0]) {
        assert!(
            (offset - target).abs() <= 50_000,
            "frame offset {offset} must sit within half a period of {target}"
        );
    }
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn a_latest_window_feed_is_sampled_by_the_host_and_reaches_the_request() {
    // W4.1 (was gap G-2): the host samples a latest-window feed into the
    // shared timeline and delivers the newest frame to the round. No block is
    // preinstalled: the frame comes from the device.
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(
        1,
        FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1_000,
            }),
            ..FeedWindow::default()
        },
        &["raw"],
    );
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "*".to_owned(),
    });
    config.source.at_ms = None;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = Some(1);
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), None);
    fx.step_until(NOW + 180 * MS);
    assert!(fx.dev.captures() > 0, "a latest-window feed is sampled by the host");
    let event_at = fx.clock.now();
    let started = fx.host.deliver(hyperreactor_kernel::triggers::Event::External, event_at);
    assert_eq!(started, 1);
    assert!(fx.settle(300), "the event round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1, "the latest frame reaches the request");
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["window"], json!("latest"));
    assert_eq!(media["planned"], json!(1));
    assert_eq!(media["filled"], json!(1));
    assert_eq!(media["complete"], json!(true), "{media}");
    assert_eq!(media["unique"], json!(1));
    let age = media["newest_age_us"].as_u64().expect("an age");
    assert!(age <= 50_000, "the latest frame is fresh: age {age} us");
    assert_eq!(media["ready_hits"], json!(0));
    assert_eq!(media["post_trigger_encodes"], json!(1), "a latest block is encoded at delivery");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn a_round_without_a_ready_entry_falls_back_to_host_encoding() {
    // Scope 6: when the ready entry is gone (invalidated, evicted or expired)
    // the round still takes its prepared block and the host encodes it on the
    // host thread; the request image is the same JPEG, as parsed from the
    // block and the configured quality.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 66;
    });
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    let block = fx.wait_block(due, 500).expect("a prepared block before the deadline");
    assert!(fx.host.preroll().ready_stats().blocks >= 1);
    let cleared = fx.host.preroll_mut().ready_invalidate(
        hyperreactor_kernel::media::ready::Invalidation::All,
    );
    assert!(cleared >= 1, "the ready entry was cleared behind the pre-roll");
    assert_eq!(fx.host.preroll().ready_stats().blocks, 0);
    assert_eq!(fx.host.preroll().prepared().len(), 1, "the prepared block is still there");

    assert!(fx.fire_round(due, 300), "the round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let expected = block_urls(&block);
    assert_eq!(content_images(&requests[0]), expected, "the fallback produces the same JPEG");
    assert_eq!(
        fx.host.image_url_calls(),
        1,
        "the host thread encoded the block that no ready entry served"
    );
    let stats = fx.host.preroll().ready_stats();
    assert_eq!(stats.hits, 0, "the store was empty: no hit");
    assert_eq!(stats.misses, 1, "the lookup on the emptied store was one miss");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

// ---------------------------------------------------------------------------
// Scope 7: programs reading frames / ROIs (ProgramCtx)
// ---------------------------------------------------------------------------

fn program_limits() -> ProgramLimits {
    ProgramLimits {
        concurrency: 4.try_into().expect("nonzero"),
        pending_per_trigger: 8.try_into().expect("nonzero"),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

/// A registry with one program entry that records what `ProgramCtx` hands it:
/// `latest_frame()` and `frame_roi(roi)`.
fn probe_program(program_id: u64, entry: &str, roi: Roi, log: ProgLog) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(program_id, program_limits()).entry(EntrySpec {
            name: entry.to_owned(),
            access: Access::Concurrent(4.try_into().expect("nonzero")),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let latest = ctx.latest_frame().map(|frame| (*frame).clone());
                let crop = ctx.frame_roi(roi);
                let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
                let call = log.len() as u64;
                log.push(ProgProbe { latest, roi: crop, call });
                ctx.reply(json!({"ok": true, "call": call}));
                Ok(())
            })),
        }),
    );
    registry
}

fn program_trigger(
    first_ms: u64,
    period_ms: u64,
    program: u64,
    function: &str,
    feeds: Vec<ContractFeed>,
) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: program,
        version: None,
        function: function.to_owned(),
    });
    config.target.policy = QueuePolicy::Ordered;
    config.schedule.max_inflight = Some(1);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.capture.feeds = feeds;
    config
}

/// Whether `inner` lies inside `outer` (same half-open rectangle rules as
/// `roi.rs`; `Roi::contains` is crate-private).
fn within(outer: Roi, inner: Roi) -> bool {
    let (ox, oy) = outer.desktop(0, 0).expect("a non-empty outer region");
    let (ow, oh) = outer.dimensions();
    let (ix, iy) = inner.desktop(0, 0).expect("a non-empty inner region");
    let (iw, ih) = inner.dimensions();
    let ox = i64::from(ox);
    let oy = i64::from(oy);
    let ix = i64::from(ix);
    let iy = i64::from(iy);
    ox <= ix && oy <= iy && ox + i64::from(ow) >= ix + i64::from(iw) && oy + i64::from(oh) >= iy + i64::from(ih)
}

/// A model Trigger that captures the whole 128 x 96 viewport for its 400 ms
/// window at 10 fps; the frames it stores are published to `FrameStore`.
fn frame_source_trigger() -> TriggerConfig {
    model_trigger_cfg(
        10_600,
        Some(1_000),
        vec![feed_cfg(1, preroll_window(400, 10.0), &["raw"])],
    )
}

#[test]
fn a_program_running_before_any_frame_reads_none() {
    let log: ProgLog = Arc::new(Mutex::new(Vec::new()));
    let registry = probe_program(40, "probe", Roi::new(0, 0, 32, 32).expect("roi"), log.clone());
    let mut fx = Fixture::with_programs(
        scene_with(128, 96, 1.0),
        DevPlan::default(),
        registry,
        log.clone(),
        |_| {},
    );
    let _handle = fx.register(0, program_trigger(10_300, 1_000, 40, "probe", vec![]));
    assert!(
        fx.run_until(800, |f| !f.log.lock().unwrap_or_else(PoisonError::into_inner).is_empty()),
        "the program ran"
    );
    let probes = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(probes.len(), 1);
    assert!(probes[0].latest.is_none(), "no frame has been published yet");
    assert!(probes[0].roi.is_none(), "there is no frame to crop");
    assert_eq!(fx.dev.captures(), 0, "a program without a capture feed captures nothing");
}

#[cfg(feature = "browser-host")]
#[test]
fn program_region_encoded_samples_stay_inside_the_grant_and_match_the_capture() {
    for (format, allowed) in [("jpeg", true), ("png", true), ("png", false)] {
        let grant = Roi::new(12, 16, 32, 32).unwrap();
        let inside = Roi::new(16, 20, 8, 12).unwrap();
        let outside = Roi::new(0, 0, 16, 16).unwrap();
        let log: ProgLog = Arc::new(Mutex::new(Vec::new()));
        let registry = probe_program(42, "probe", if allowed { inside } else { outside }, log.clone());
        let plan = DevPlan {
            encode: Some(if format == "png" { png_sample } else {
                |_, frame| {
                    frame.bytes = codec::encode_jpeg(&frame.bytes, frame.w, frame.h, 85).unwrap();
                    frame.format = "jpeg".into();
                }
            }),
            ..DevPlan::default()
        };
        let mut fx = Fixture::with_programs(
            scene_with(128, 96, 1.0), plan, registry, log.clone(),
            |config| config.device.capture_format = format.into(),
        );
        fx.register(0, frame_source_trigger());
        // A slow reader sees the full viewport most recently published by the
        // other Trigger. Both the implicit and the requested crop must be local.
        let window = FeedWindow { range_ms: Some([-1_000, 0]), fps: Some(1.0), ..Default::default() };
        let feed = feed_with_roi(5, (12, 16, 32, 32), window, &["raw"]);
        fx.register(1, program_trigger(10_700, 1_000, 42, "probe", vec![feed]));
        assert!(fx.run_until(1_500, |f| !f.log.lock().unwrap().is_empty()));
        let probes = log.lock().unwrap();
        let latest = probes[0].latest.as_ref().expect("only the granted pixels");
        assert_eq!(probes[0].roi.is_some(), allowed);
        let source = fx.host.preroll().timeline().frames().find(|f| f.id == latest.id).unwrap();
        assert!(source.encoded);
        assert_eq!((source.width, source.height), (128, 96));
        let expected = codec::rgba8(source).unwrap();
        let crop = probes[0].roi.as_ref().map(|frame| (frame, inside));
        for (sample, region) in std::iter::once((latest, grant)).chain(crop) {
            assert!(!sample.encoded);
            assert_eq!(sample.geometry, region);
            assert_eq!(sample.id, source.id);
            assert_eq!(sample.captured_us, source.captured_us);
            assert_eq!(sample.scene, source.scene);
            assert_eq!(sample.sequence, source.sequence);
            let (x, y) = region.desktop(0, 0).unwrap();
            let (w, h) = region.dimensions();
            assert_eq!((sample.width, sample.height), (w, h));
            assert_eq!(sample.pixels.len(), (w * h * 4) as usize);
            for row in 0..h {
                let start = ((y as u32 + row) * 128 + x as u32) as usize * 4;
                let offset = (row * w * 4) as usize;
                let len = w as usize * 4;
                assert_eq!(&sample.pixels[offset..offset + len], &expected[start..start + len]);
            }
        }
    }
}

#[test]
fn program_ctx_reads_the_latest_published_frame_and_crops_inside_it() {
    let log: ProgLog = Arc::new(Mutex::new(Vec::new()));
    let inside = Roi::new(0, 0, 32, 32).expect("roi");
    let registry = probe_program(40, "probe", inside, log.clone());
    let mut fx = Fixture::with_programs(
        scene_with(128, 96, 1.0),
        DevPlan::default(),
        registry,
        log.clone(),
        |_| {},
    );
    let _source = fx.register(0, frame_source_trigger());
    let _reader = fx.register(1, program_trigger(10_700, 1_000, 40, "probe", vec![]));
    assert!(
        fx.run_until(1_500, |f| !f.log.lock().unwrap_or_else(PoisonError::into_inner).is_empty()),
        "the program ran after the source Trigger captured; captures={}, prepared={:?}",
        fx.dev.captures(),
        fx.host.preroll().prepared()
    );
    let probes = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(probes.len(), 1);
    let latest = probes[0]
        .latest
        .as_ref()
        .expect("the program read the latest published frame through ProgramCtx::latest_frame");
    assert_eq!((latest.width, latest.height), (128, 96));
    assert_eq!(latest.geometry, Roi::new(0, 0, 128, 96).expect("viewport"));
    // The captured frame belongs to the source Trigger's pre-roll window: it
    // was sampled at an instant 50 ms before one of the window's instants.
    assert!(latest.captured_us <= fx.clock.now());
    let crop = probes[0]
        .roi
        .as_ref()
        .expect("ProgramCtx::frame_roi crops a region inside the frame");
    assert_eq!(crop.id, latest.id);
    assert_eq!((crop.width, crop.height), (32, 32));
    assert_eq!(crop.geometry, inside);
    assert_eq!(crop.pixels.len(), 32 * 32 * 4);
    for row in 0..32usize {
        let src = &latest.pixels[row * 128 * 4..row * 128 * 4 + 32 * 4];
        let dst = &crop.pixels[row * 32 * 4..(row + 1) * 32 * 4];
        assert_eq!(src, dst, "cropped row {row} matches the source frame");
    }
    // A ROI outside the frame is refused by the crop (out of bounds).
    assert!(fx.settle(500), "the source Trigger's round also ends");
}

#[test]
fn a_program_without_view_still_reads_the_latest_frame_through_program_ctx() {
    // Scope 7: reading frames through ProgramCtx must obey VIEW. The
    // ProgramCtx interface has no VIEW check: `latest_frame()` and
    // `frame_roi()` read the host-wide FrameStore directly. This assertion
    // fails until the host passes the reader's VIEW (and region) to the
    // program's frame reads.
    let log: ProgLog = Arc::new(Mutex::new(Vec::new()));
    let registry = probe_program(41, "probe", Roi::new(0, 0, 32, 32).expect("roi"), log.clone());
    let mut fx = Fixture::with_programs(
        scene_with(128, 96, 1.0),
        DevPlan::default(),
        registry,
        log.clone(),
        |_| {},
    );
    let _source = fx.register(0, frame_source_trigger());
    let no_view = Rights::FIRE | Rights::COMMIT | Rights::RENEW | Rights::RUN;
    let reader = fx
        .host
        .register(
            1,
            Ring::Reactor,
            no_view,
            Arc::new(program_trigger(10_700, 1_000, 41, "probe", vec![])),
            NOW,
        )
        .expect("a program Trigger without VIEW registers");
    assert!(!fx.host.kernel().permits(reader, Rights::VIEW));
    assert!(
        fx.run_until(1_500, |f| !f.log.lock().unwrap_or_else(PoisonError::into_inner).is_empty()),
        "the program without VIEW ran; captures={}",
        fx.dev.captures()
    );
    let probes = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(probes.len(), 1);
    assert!(
        probes[0].latest.is_none(),
        "a program whose Trigger has no VIEW must read no frame; latest_frame() returned {:?}",
        probes[0].latest.as_ref().map(|frame| (frame.id, frame.width, frame.height, frame.geometry))
    );
    assert!(
        probes[0].roi.is_none(),
        "a program whose Trigger has no VIEW must not crop frames either; frame_roi() returned {:?}",
        probes[0].roi.as_ref().map(|frame| (frame.id, frame.width, frame.height, frame.geometry))
    );
}

#[test]
fn a_program_declared_over_a_small_roi_reads_pixels_outside_its_region() {
    // Scope 7: region authorization for ProgramCtx. The reader declares a
    // 32 x 32 capture feed and has VIEW, while the published frame is the
    // whole 128 x 96 viewport captured for another Trigger. ProgramCtx has no
    // region check: latest_frame() hands it the full viewport and frame_roi()
    // crops a region completely outside the declared one.
    let log: ProgLog = Arc::new(Mutex::new(Vec::new()));
    let authorized = Roi::new(0, 0, 32, 32).expect("authorized");
    let outside = Roi::new(96, 64, 32, 32).expect("outside");
    let registry = probe_program(42, "probe", outside, log.clone());
    let mut fx = Fixture::with_programs(
        scene_with(128, 96, 1.0),
        DevPlan::default(),
        registry,
        log.clone(),
        |_| {},
    );
    let _source = fx.register(0, frame_source_trigger());
    // A latest-window feed: the pre-roll plans captures only for `preroll_ms`
    // windows, so this feed is never captured for, but it still declares the
    // region this Trigger is allowed to observe.
    let mut declared = feed_with_roi(5, (0, 0, 32, 32), FeedWindow::default(), &["raw"]);
    declared.window.latest = Some(LatestWindow {
        count: 1,
        max_age_ms: 1_000,
    });
    let _reader = fx.register(1, program_trigger(10_700, 1_000, 42, "probe", vec![declared]));
    assert!(
        fx.run_until(1_500, |f| !f.log.lock().unwrap_or_else(PoisonError::into_inner).is_empty()),
        "the program ran; captures={}",
        fx.dev.captures()
    );
    let probes = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(probes.len(), 1);
    let probe = &probes[0];
    let latest = probe.latest.as_ref();
    let latest_outside = latest.is_some_and(|frame| !within(authorized, frame.geometry));
    let roi_outside = probe.roi.is_some();
    assert!(
        !latest_outside && !roi_outside,
        "a program whose declared region is {:?} must not receive frames or crops outside it; \
         latest_frame() = {:?}, frame_roi({:?}) = {:?}",
        authorized,
        latest.map(|frame| (frame.id, frame.width, frame.height, frame.geometry)),
        outside,
        probe.roi.as_ref().map(|frame| (frame.id, frame.width, frame.height, frame.geometry)),
    );
    if let Some(frame) = latest {
         assert!(
            within(authorized, frame.geometry),
            "the latest frame handed to the program covers {:?}, outside its declared {:?}",
            frame.geometry,
            authorized
        );
    }
}

// ---------------------------------------------------------------------------
// W4 acceptance additions (w4-media): latest / non-timed / anchors / counters
// ---------------------------------------------------------------------------

fn feed_latest(id: u32, count: u32, max_age_ms: u64, formats: &[&str]) -> ContractFeed {
    feed_cfg(
        id,
        FeedWindow {
            latest: Some(LatestWindow { count, max_age_ms }),
            ..FeedWindow::default()
        },
        formats,
    )
}

#[test]
fn w4_latest_and_preroll_positive_control_with_the_same_device() {
    // Positive control: 200 ms at 10 FPS, raw, first round at 11 s.
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    assert!(fx.fire_round(due, 300), "the positive-control round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1);
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(3), "{media}");
    assert_eq!(media["unique"], json!(3), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    // The captures are requested up to one lead (50 ms, half a 10 FPS period)
    // early, so each frame sits within half a period of its planned instant.
    let offsets: Vec<i64> = media["frame_offsets_us"]
        .as_array()
        .expect("offsets")
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(offsets.len(), 3);
    for (offset, target) in offsets.iter().zip([-200_000i64, -100_000, 0]) {
        assert!(
            (offset - target).abs() <= 50_000,
            "frame offset {offset} must be within half a period of {target}: {media}"
        );
    }
    assert_eq!(media["ready_hits"], json!(1), "{media}");
    assert_eq!(media["post_trigger_encodes"], json!(0), "{media}");
    assert_eq!(fx.dev.captures(), 3, "the three planned instants were captured");

    // Latest-only feed on the same 64x48 device, with no preinstalled frames.
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_latest(1, 1, 1_000, &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.step_until(due);
    let captures = fx.dev.captures();
    assert!(captures >= 10, "continuous sampling feeds the timeline: {captures} captures");
    assert!(fx.settle(300), "the latest round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0]).len(), 1, "the latest frame enters the request");
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["window"], json!("latest"));
    assert_eq!(media["planned"], json!(1), "{media}");
    assert_eq!(media["filled"], json!(1), "{media}");
    assert_eq!(media["unique"], json!(1), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    let age = media["newest_age_us"].as_u64().expect("a frame age");
    assert!(age <= 30_000, "the latest frame is fresh: age {age} us");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn w4_non_timed_sources_and_four_windows_matrix() {
    #[derive(Clone, Copy, Debug)]
    enum Source {
        External,
        Condition,
        Signal,
    }
    for source in [Source::External, Source::Condition, Source::Signal] {
        for kind in ["latest", "at_ms", "range_ms", "preroll_ms"] {
            let mut fx = Fixture::new(DevPlan::default());
            let mut feed = feed_cfg(7, FeedWindow::default(), &["raw"]);
            match kind {
                "latest" => {
                    feed.window.latest = Some(LatestWindow { count: 1, max_age_ms: 1_000 });
                }
                "at_ms" => feed.window.at_ms = Some(-100),
                "range_ms" => {
                    feed.window.range_ms = Some([-200, 0]);
                    feed.window.fps = Some(10.0);
                }
                _ => {
                    feed.window.preroll_ms = Some(200);
                    feed.window.fps = Some(10.0);
                }
            }
            let mut config = model_trigger_cfg(11_000, None, vec![feed]);
            config.limits.budget.rpm_class = RpmClass::Shared;
            config.limits.max_fires = Some(1);
            match source {
                Source::External => {
                    config.source.kind = SourceKind::External;
                    config.source.at_ms = None;
                    config.source.external = Some(ExternalSpec { channel: "bridge".to_owned() });
                }
                Source::Condition => {
                    config.source.kind = SourceKind::Condition;
                    config.source.at_ms = None;
                    config.source.condition = Some(ConditionSpec {
                        r#ref: "lane:1".to_owned(),
                        edge: Edge::Rising,
                        cooldown_ms: 0,
                    });
                }
                Source::Signal => {
                    config.source.kind = SourceKind::Signal;
                    config.source.at_ms = None;
                    config.source.signal = Some(SignalSpec { name: "tick".to_owned() });
                }
            }
            let handle = fx.register(0, config);
            assert_eq!(fx.host.kernel().next_due_us(handle), None, "{source:?}/{kind}");
            // 305 ms: the 300 ms live tick has been captured and returned.
            fx.step_until(NOW + 305 * MS);
            assert!(
                fx.dev.captures() >= 3,
                "{source:?}/{kind}: live sampling captured {}",
                fx.dev.captures()
            );
            let at = fx.clock.now();
            let event = match source {
                Source::External => hyperreactor_kernel::triggers::Event::ExternalChannel {
                    channel: "bridge".to_owned(),
                },
                Source::Condition => hyperreactor_kernel::triggers::Event::ConditionNamed {
                    name: "lane:1".to_owned(),
                    value: true,
                },
                Source::Signal => hyperreactor_kernel::triggers::Event::Signal {
                    name: "tick".to_owned(),
                },
            };
            let started = fx.host.deliver(event, at);
            assert_eq!(started, 1, "{source:?}/{kind} fires");
            assert!(fx.settle(300), "{source:?}/{kind}: the round ends");
            let requests = fx.transport.requests();
            assert_eq!(requests.len(), 1, "{source:?}/{kind}");
            assert_eq!(
                content_images(&requests[0]).len(),
                1,
                "{source:?}/{kind}: the window image enters the final request"
            );
            let assembled = fx.events(EventKind::RoundAssembled);
            let media = &assembled[0].data["media"][0];
            assert_eq!(media["window"], json!(kind), "{source:?}/{kind}: {media}");
            let planned = match kind {
                "latest" | "at_ms" => 1,
                _ => 3,
            };
            assert_eq!(media["planned"], json!(planned), "{source:?}/{kind}: {media}");
            assert_eq!(media["filled"], json!(planned), "{source:?}/{kind}: {media}");
            assert_eq!(media["unique"], json!(planned), "{source:?}/{kind}: {media}");
            assert_eq!(media["complete"], json!(true), "{source:?}/{kind}: {media}");
            assert_eq!(media["anchor_us"], json!(at), "{source:?}/{kind}: {media}");
            assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1, "{source:?}/{kind}");
        }
    }
}

#[test]
fn w4_history_anchor_excludes_frames_after_the_deadline_and_latest_takes_150() {
    let t0 = 20_000_000u64;
    let deadline = t0 + 100 * MS;
    let now = t0 + 150 * MS;
    let roi = area_roi();
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    timeline.set_viewport(roi, 1.0);
    for (id, at) in [(80u64, 80), (100, 100), (120, 120), (150, 150)] {
        timeline.push(timeline_frame(id, t0 + at * MS, 1, roi));
    }
    // History is anchored at the planned 100 ms deadline although the host is
    // only scheduled at 150 ms: the 120 ms and 150 ms frames never enter it.
    let history = timeline_feed(Window::RangeMs { range_ms: [-20, 0], fps: 50.0 });
    let selection = timeline.select_for_deadline(deadline, &history, now);
    assert_eq!(ids(&selection), vec![80, 100], "history stops at the anchor");
    assert!(selection.frames.iter().all(|frame| frame.captured_us <= deadline));
    assert_eq!(selection.bound_us, deadline);
    // Latest reads up to the actual scheduling instant: the 150 ms frame is
    // the newest one and is chosen.
    let latest = timeline_feed(Window::Latest { count: 2, max_age_ms: 1000 });
    let selection = timeline.select_at(&latest, deadline, now);
    assert_eq!(ids(&selection), vec![120, 150]);
    assert_eq!(selection.bound_us, now);
    // Sampling before the anchor cannot use a frame that has not arrived yet.
    let early = timeline.select_prepared(&history, deadline, t0 + 80 * MS);
    assert!(
        ids(&early).iter().all(|id| *id <= 80),
        "an early sample only sees arrived frames: {:?}",
        ids(&early)
    );
    assert!(early.bound_us <= t0 + 80 * MS);
    // at_ms at the anchor uses the anchor frame, never a later one.
    let at = timeline_feed(Window::AtMs { at_ms: 0 });
    let selection = timeline.select_for_deadline(deadline, &at, now);
    assert_eq!(ids(&selection), vec![100]);
    let beyond = timeline_feed(Window::AtMs { at_ms: 20 });
    let selection = timeline.select_for_deadline(deadline, &beyond, now);
    assert!(ids(&selection).is_empty(), "at_ms past the anchor is NotYet");
    assert_eq!(selection.missing[0].reason, MissingReason::NotYet);
}

#[test]
fn w4_round_report_separates_completeness_ready_hits_and_host_encodes() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    // Complete window, ready entry present: one store hit, no post-trigger encode.
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed.clone()]);
    let _handle = fx.register(0, config);
    assert!(fx.fire_round(due, 300));
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(3), "{media}");
    assert_eq!(media["unique"], json!(3), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    assert_eq!(media["ready_hits"], json!(1), "{media}");
    assert_eq!(media["post_trigger_encodes"], json!(0), "{media}");
    // Same input, but the ready entry is cleared before the trigger fires:
    // the block is still complete, but the host had to encode it after the
    // trigger and the hit counter stays zero.
    let mut fx = Fixture::new(DevPlan::default());
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    let _block = fx.wait_block(due, 500).expect("a prepared block before the deadline");
    let cleared = fx
        .host
        .preroll_mut()
        .ready_invalidate(hyperreactor_kernel::media::ready::Invalidation::All);
    assert!(cleared >= 1, "the ready entry was cleared");
    assert!(fx.settle_at(due, 300), "the round ends");
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(3), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    assert_eq!(media["ready_hits"], json!(0), "{media}");
    assert_eq!(media["post_trigger_encodes"], json!(1), "{media}");
    assert_eq!(fx.transport.requests().len(), 1);
    assert_eq!(content_images(&fx.transport.requests()[0]).len(), 1);
}

// W4.5 measurement: rates x lead, deterministic raw and real encoder pool.
#[test]
fn w4_high_fps_supported_rates_and_explicit_lead_zero_degrade() {
    let mut supported_rounds = 0usize;
    let mut supported_ready = 0usize;
    let mut supported_fallback = 0usize;
    for (group, formats) in [
        ("raw", &["raw"][..]),
        ("raw+flow", &["raw", "flow"][..]),
    ] {
        for lead_us in [0u64, 30_000, 50_000] {
            for fps in [10.0f64, 20.0, 30.0, 50.0] {
                let mut fx = Fixture::with_tune(DevPlan::default(), |cfg| {
                    cfg.preroll.lead_us = lead_us;
                });
                let first_ms = 11_000u64;
                let period_ms = 500u64;
                let feed = feed_cfg(1, preroll_window(200, fps), formats);
                let mut config = model_trigger_cfg(first_ms, Some(period_ms), vec![feed]);
                config.limits.max_fires = Some(2);
                config.lifecycle.renew_mode = RenewMode::Auto;
                let _handle = fx.register(0, config);
                let end = NOW + (first_ms + period_ms * 3 + 300) * MS;
                let started = std::time::Instant::now();
                while fx.clock.now() < end && fx.transport.requests().len() < 2 {
                    // 5 ms host steps: fine enough for a 200 ms window at every
                    // measured rate, five times fewer sleeps than the 1 ms step.
                    fx.step_by(5 * MS);
                    // If the next 5 ms step is a period deadline, let the
                    // asynchronous capture reply and the encoder result land
                    // first at the current instant. Simulated time, capture
                    // instants and the window are unchanged; this only stops
                    // an overloaded test machine from making the encoder
                    // finish one step after the deadline.
                    let next = fx.clock.now() + 5 * MS;
                    let due0 = first_ms as i128 * MS as i128;
                    let period = period_ms as i128 * MS as i128;
                    let phase = (next as i128 - due0).rem_euclid(period);
                    if phase == 0 {
                        fx.wait_encoded_until(next);
                    }
                }
                let elapsed_us = started.elapsed().as_micros();
                let assembled = fx.events(EventKind::RoundAssembled);
                eprintln!(
                    "W4FPS group={group} lead_us={lead_us} fps={fps} rounds={} captures={} wall_us={elapsed_us}",
                    assembled.len(),
                    fx.dev.captures()
                );
                for (i, event) in assembled.iter().enumerate() {
                    let m = &event.data["media"][0];
                    eprintln!(
                        "W4FPS   round={i} planned={} filled={} unique={} complete={} missing={} age_us={} ready_hits={} host_encodes={} offsets={:?}",
                        m["planned"], m["filled"], m["unique"], m["complete"], m["missing"],
                        m["newest_age_us"], m["ready_hits"], m["post_trigger_encodes"],
                        m["frame_offsets_us"],
                    );
                }
                assert_eq!(assembled.len(), 2, "two measured rounds for {group}/{lead_us}/{fps}");
                for event in &assembled {
                    let m = &event.data["media"][0];
                    if lead_us == 0 {
                        // Lead zero cannot capture the deadline instant before
                        // the deadline, so this timed pre-roll window has no
                        // prepared block when its round fires. The round is
                        // degraded (no image) and every planned position is
                        // reported missing; no image is invented or counted.
                        assert_eq!(m["complete"], json!(false), "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(m["filled"], json!(0), "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(m["missing"], m["planned"], "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(m["ready_hits"], json!(0), "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(
                            m["post_trigger_encodes"],
                            json!(0),
                            "{group}/{lead_us}/{fps}: {m}"
                        );
                    } else {
                        // With time to prepare (lead 30 ms; capped to half a
                        // period at high rates) every planned instant of every
                        // round is complete. Each image comes either from the
                        // ready store or from a host fallback; the measured
                        // fallback rate is reported in the row above.
                        assert_eq!(m["complete"], json!(true), "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(m["planned"], m["filled"], "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(m["missing"], json!(0), "{group}/{lead_us}/{fps}: {m}");
                        assert_eq!(
                            m["ready_hits"].as_u64().unwrap_or(0)
                                + m["post_trigger_encodes"].as_u64().unwrap_or(0),
                            formats.len() as u64,
                            "{group}/{lead_us}/{fps}: {m}"
                        );
                        supported_rounds += 1;
                        if m["post_trigger_encodes"] == json!(0) {
                            supported_ready += 1;
                        } else {
                            supported_fallback += 1;
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "W4FPS SUMMARY supported_rounds={supported_rounds} ready_store_rounds={supported_ready} host_fallback_rounds={supported_fallback}"
    );
    assert!(
        supported_fallback < supported_rounds,
        "supported rates must be served by the ready store in most rounds, not only host fallbacks: {supported_fallback}/{supported_rounds}"
    );
}

#[test]
fn w4_missing_reasons_are_separate_no_warmup_stale_out_of_retention_and_revoked() {
    // 1. No warm-up: the event fires before any capture has happened.
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_latest(1, 1, 1_000, &["raw"]);
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.at_ms = None;
    config.source.external = Some(ExternalSpec { channel: "*".to_owned() });
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = Some(1);
    let handle = fx.register(0, config);
    assert_eq!(fx.host.kernel().next_due_us(handle), None);
    assert_eq!(fx.host.deliver(hyperreactor_kernel::triggers::Event::External, NOW), 1);
    assert!(fx.settle(300));
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(content_images(&requests[0]).is_empty(), "no frame is invented without a warm-up");
    assert!(
        fx.events(EventKind::FrameMissing).iter().any(|event| {
            event.data["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("no frame in the requested window"))
        }),
        "the no-warm-up miss has its own reason: {:?}",
        event_json(&fx.events(EventKind::FrameMissing))
    );
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(1), "{media}");
    assert_eq!(media["filled"], json!(0), "{media}");
    assert_eq!(media["complete"], json!(false), "{media}");
    assert_eq!(media["missing"], json!(1), "{media}");

    // 2. Stale: the only frame is older than max_age_ms -> TooOld, not a hit.
    let roi = area_roi();
    let mut timeline = Timeline::new(1 << 20, 10_000_000);
    timeline.set_viewport(roi, 1.0);
    timeline.push(timeline_frame(1, 20_150_000, 1, roi));
    let old = timeline_feed(Window::Latest { count: 1, max_age_ms: 20 });
    let selection = timeline.select_at(&old, 20_200_000, 20_200_000);
    assert!(selection.frames.is_empty(), "a 50 ms old frame is not within a 20 ms age bound");
    assert_eq!(selection.missing[0].reason, MissingReason::TooOld);
    // 3. Out of retention: the target lies before the retention window.
    let selection = timeline.select(
        &timeline_feed(Window::AtMs { at_ms: -10_001 }),
        20_000_000,
    );
    assert!(selection.frames.is_empty());
    assert_eq!(selection.missing[0].reason, MissingReason::OutOfRetention);

    // 4. Authorization: after VIEW is revoked there are no more captures and
    // the event round gets no image; the refusal names the reason.
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_latest(1, 1, 1_000, &["raw"]);
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.at_ms = None;
    config.source.external = Some(ExternalSpec { channel: "*".to_owned() });
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = Some(1);
    let handle = fx.register(0, config);
    fx.step_until(NOW + 100 * MS);
    let before = fx.dev.captures();
    assert!(before > 0, "frames were sampled while VIEW was held");
    assert!(fx.host.kernel_mut().revoke(None, handle, Rights::VIEW, |_, _, _| true));
    fx.step_until(NOW + 250 * MS);
    assert_eq!(fx.dev.captures(), before, "no capture for a reader without VIEW");
    assert_eq!(
        fx.host.deliver(hyperreactor_kernel::triggers::Event::External, fx.clock.now()),
        1
    );
    assert!(fx.settle(300));
    let requests = fx.transport.requests();
    assert!(
        requests.is_empty(),
        "a round whose frame feed lost VIEW is refused before any request"
    );
    assert!(
        fx.events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == json!("view revoked")),
        "the refusal has its own reason: {:?}",
        event_json(&fx.events(EventKind::FrameMissing))
    );
}

#[test]
fn w4_stop_firing_stops_live_sampling_and_its_wakeups() {
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_latest(1, 1, 1_000, &["raw"]);
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.at_ms = None;
    config.source.external = Some(ExternalSpec { channel: "*".to_owned() });
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = None;
    let handle = fx.register(0, config);
    fx.step_until(NOW + 100 * MS);
    let captures = fx.dev.captures();
    assert!(captures > 0, "the event trigger is sampled while it may fire");
    assert!(fx.host.kernel_mut().stop_firing(handle));
    fx.step_until(NOW + 400 * MS);
    assert_eq!(
        fx.dev.captures(),
        captures,
        "stop_firing ends continuous sampling: no capture in 300 ms"
    );
    let preroll_wake = fx.host.preroll().next_wake_us(&fx.host);
    assert!(
        preroll_wake.is_none(),
        "no live wake-up is left for a stopped trigger: {preroll_wake:?}"
    );
    assert_eq!(
        fx.host.deliver(hyperreactor_kernel::triggers::Event::External, fx.clock.now()),
        0
    );
}

#[test]
fn w4_one_of_three_frame_window_is_not_complete() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut plan = DevPlan::default();
    plan.failed_captures = vec![1, 2];
    let mut fx = Fixture::new(plan);
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let _handle = fx.register(0, config);
    fx.step_until(due + 20 * MS);
    let _ = fx.settle(200);
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        content_images(&requests[0]).len(),
        1,
        "the one captured frame still produces an image"
    );
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(1), "{media}");
    assert_eq!(media["unique"], json!(1), "{media}");
    assert_eq!(media["missing"], json!(2), "{media}");
    assert_eq!(media["complete"], json!(false), "one of three is not a window: {media}");
}

#[test]
fn w4_duplicate_capture_timestamps_are_counted_as_duplicates() {
    let same = NOW + 10 * MS;
    let mut plan = DevPlan::default();
    plan.started = vec![same, same, same];
    let mut fx = Fixture::new(plan);
    let feed = feed_latest(1, 3, 1_000, &["raw"]);
    let mut config = model_trigger_cfg(11_000, None, vec![feed]);
    config.source.kind = SourceKind::External;
    config.source.at_ms = None;
    config.source.external = Some(ExternalSpec { channel: "*".to_owned() });
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.max_fires = Some(1);
    let _handle = fx.register(0, config);
    fx.step_until(NOW + 25 * MS);
    assert!(fx.dev.captures() >= 3, "three captures with the same started_us");
    assert_eq!(
        fx.host.deliver(hyperreactor_kernel::triggers::Event::External, fx.clock.now()),
        1
    );
    assert!(fx.settle(300));
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["planned"], json!(3), "{media}");
    assert_eq!(media["filled"], json!(3), "{media}");
    assert_eq!(media["unique"], json!(3), "{media}");
    assert_eq!(media["complete"], json!(true), "{media}");
    assert_eq!(
        media["duplicates"],
        json!(1),
        "a later frame repeats an earlier frame's capture instant: {media}"
    );
}

// ---------------------------------------------------------------------------
// Trigger field effect: input.blocks[*].sample_at reaches the final payload
// ---------------------------------------------------------------------------

/// One sample_at mode against a periodic round whose deadline is 11_200 ms:
/// the only concurrency slot is held by an external round until 11_212 ms, so
/// the round is assembled later than its scheduled deadline. The feed is a
/// latest window (count 1) or a historical range; `reference` is staged by
/// the trusted host.
fn run_sample_at_mode(
    sample_at: &str,
    window: FeedWindow,
    stage_reference: bool,
) -> (Vec<String>, Vec<u64>, u64, Value, Vec<String>) {
    run_sample_at_mode_with_source(sample_at, window, stage_reference, "feed:1")
}

/// The same scenario with the block's `source` spelling chosen by the caller:
/// `feed:01` and `feed:001` are the same numeric feed as `feed:1`.
fn run_sample_at_mode_with_source(
    sample_at: &str,
    window: FeedWindow,
    stage_reference: bool,
    source: &str,
) -> (Vec<String>, Vec<u64>, u64, Value, Vec<String>) {
    use hyperreactor_kernel::host::assembly::{
        PreparedBlock as StageBlock, PreparedImage, PreparedSample, capture_feed_key,
    };
    let transport = ScriptedTransport::new(vec![
        // The external holder stays open until the test cancels it.
        vec![Step::Block],
        vec![Step::Event(TransportEvent::Completed { usage: None })],
    ]);
    let mut fx = Fixture::with_transport(DevPlan::default(), transport.clone());
    // The external round that holds the one ordinary concurrency slot.
    let mut holder = TriggerConfig::default();
    holder.source.kind = SourceKind::External;
    holder.source.external = Some(ExternalSpec { channel: "hold".to_owned() });
    holder.target.kind = TargetKind::Llm;
    holder.inference.protocol = Protocol::Functions;
    holder.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "hold the slot".to_owned(),
        ..BlockSpec::default()
    }];
    holder.schedule.max_inflight = Some(4);
    holder.limits.max_fires = Some(10);
    holder.limits.expires_at_us = Some(u64::MAX / 2);
    holder.limits.budget.rpm_class = RpmClass::Shared;
    holder.lifecycle.renew_mode = RenewMode::Auto;
    let holder_handle = fx.register(0, holder);
    // The sampled periodic Trigger: first slot 11_200 ms, period 10 s.
    let feed = feed_cfg(1, window, &["raw"]);
    let mut sampled = model_trigger_cfg(11_200, Some(10_000), vec![feed]);
    sampled.input.blocks.push(BlockSpec {
        kind: BlockKind::Image,
        source: Some(source.to_owned()),
        sample_at: hyperreactor_kernel::contract::config::SampleAt::parse(sample_at)
            .expect("a sample_at value"),
        ..BlockSpec::default()
    });
    sampled.schedule.max_inflight = Some(4);
    // No Grace round: the sampled round is the only request after the holder.
    sampled.lifecycle.renew_mode = RenewMode::Auto;
    sampled.limits.max_fires = Some(4);
    let sampled_handle = fx.register(1, sampled);
    if stage_reference {
        let at = fx.clock.now();
        fx.host.stage_for_live(StageBlock {
            feed: capture_feed_key(1),
            sample: PreparedSample::Images(vec![PreparedImage {
                url: "data:image/jpeg;base64,REFERENCE-STAGED".to_owned(),
                width: 64,
                height: 48,
                pinned: false,
                captured_us: at,
                annotations: Vec::new(),
            }]),
            prepared_us: at,
            generation: 1,
        });
    }
    // Let the continuous sampling stream fill the shared timeline.
    fx.step_until(11_199 * MS);
    let started = fx.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "hold".to_owned() },
        fx.clock.now(),
    );
    assert_eq!(started, 1, "the holder round starts");
    for _ in 0..400 {
        fx.step();
        if transport.requests().len() == 1 {
            break;
        }
    }
    // Its stream stays blocked in the transport from now on.
    // Advance past the scheduled deadline 11_200 ms: the periodic round is
    // refused for concurrency there (no other ordinary slot exists).
    fx.step_until(11_211 * MS);
    let waits: Vec<_> = fx
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| {
            event.trigger == Some(sampled_handle) && event.kind == EventKind::AdmissionWait
        })
        .collect();
    assert!(
        waits.iter().any(|event| event.data["reason"] == json!("concurrency limit reached")),
        "the periodic round was refused for concurrency at its deadline: {waits:?}"
    );
    // Ingest every capture reply that has arrived while the slot is held.
    for _ in 0..8 {
        let now = fx.clock.now();
        fx.host.step(now);
        thread::sleep(Duration::from_millis(1));
    }
    // Release the slot: the refused periodic round is offered again at the
    // later firing instant, while its deadline stays 11_200 ms.
    let holder_round = fx
        .host
        .rounds()
        .iter()
        .find(|round| round.source == holder_handle)
        .map(|round| round.id)
        .expect("the holder round is in flight");
    hyperreactor_kernel::host::llm::cancel_round(
        &mut fx.host,
        holder_round,
        "release the slot",
        fx.clock.now(),
    );
    fx.step();
    assert!(fx.settle(600), "the sampled round completes");
    let requests = fx.transport.requests();
    let sampled_request = requests.last().expect("the sampled request");
    assert!(
        serde_json::to_string(&sampled_request.input).unwrap().contains("describe what changed"),
        "the last request belongs to the sampled periodic round"
    );
    let images = content_images(sampled_request);
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = assembled
        .last()
        .and_then(|event| event.data["media"].as_array().cloned())
        .and_then(|reports| reports.into_iter().find(|report| report["feed"] == json!(1)))
        .expect("the capture feed has a media report");
    let frame_times: Vec<u64> = media["frame_times_us"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|time| time.as_u64())
        .collect();
    let anchor = media["anchor_us"].as_u64().expect("an anchor");
    let missing: Vec<String> = fx
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
        .collect();
    (images, frame_times, anchor, media, missing)
}

#[test]
fn sample_at_latest_and_history_and_event_reach_distinct_final_payloads() {
    let latest_window = FeedWindow {
        latest: Some(LatestWindow { count: 1, max_age_ms: 5_000 }),
        ..FeedWindow::default()
    };
    let range_window = FeedWindow {
        range_ms: Some([-150, 0]),
        fps: Some(10.0),
        ..FeedWindow::default()
    };
    let due = 11_200 * MS;
    // `latest`: the window is moved to the assembly instant (after the
    // deadline), so it sees the newest frame captured in the wait.
    let (latest_images, latest_times, latest_anchor, latest_media, _) =
        run_sample_at_mode("latest", latest_window.clone(), false);
    assert_eq!(latest_images.len(), 1, "latest carries one image: {latest_media}");
    assert_eq!(latest_anchor, due, "the media report keeps the scheduled anchor");
    assert!(
        latest_times.iter().any(|time| *time > due),
        "latest saw a frame newer than the deadline: {latest_times:?}"
    );
    // `event`: the snapshot of the event instant (the deadline), so no frame
    // captured after it can enter the payload, however late the request is.
    let (event_images, event_times, event_anchor, event_media, _) =
        run_sample_at_mode("event", latest_window.clone(), false);
    assert_eq!(event_images.len(), 1, "event carries one image: {event_media}");
    assert_eq!(event_anchor, due);
    assert!(
        event_times.iter().all(|time| *time <= due),
        "event never sees a frame newer than the event: {event_times:?}"
    );
    assert_ne!(event_images, latest_images, "event and latest take different frames");
    assert!(
        event_times.iter().max() < latest_times.iter().max(),
        "event is older than latest: {event_times:?} vs {latest_times:?}"
    );
    // `history`: the configured historical window, anchored at the event
    // instant. It holds several frames, all at or before the deadline, even
    // though the request is assembled later than latest looks.
    let (history_images, history_times, history_anchor, history_media, _) =
        run_sample_at_mode("history", range_window, false);
    assert_eq!(history_anchor, due, "history is anchored at the event instant: {history_media}");
    assert_eq!(history_media["window"], json!("range_ms"));
    assert!(
        history_media["unique"].as_u64().unwrap_or(0) >= 2
            && history_media["filled"].as_u64().unwrap_or(0) >= 2,
        "history carries the range's frames, not one snapshot: {history_media}"
    );
    assert!(
        history_times.iter().all(|time| *time <= due),
        "history is bounded by its anchor, not by the assembly instant: {history_times:?} {history_media}"
    );
    assert!(
        latest_times.iter().any(|time| *time > due) && history_times.iter().all(|time| *time <= due),
        "latest and history use different time anchors: latest {latest_times:?} history {history_times:?}"
    );
    assert_ne!(history_images, event_images, "history is a range, not the event snapshot");
    assert_ne!(history_images, latest_images, "history does not read past its anchor like latest");
}

#[test]
fn sample_at_reference_uses_only_the_explicitly_staged_resource() {
    let latest_window = FeedWindow {
        latest: Some(LatestWindow { count: 1, max_age_ms: 5_000 }),
        ..FeedWindow::default()
    };
    // With a trusted staged reference the payload carries exactly that image,
    // not a sampled frame, even though the timeline is full.
    let (images, _times, anchor, media, _) =
        run_sample_at_mode("reference", latest_window.clone(), true);
    assert_eq!(anchor, 11_200 * MS);
    assert_eq!(
        images,
        vec!["data:image/jpeg;base64,REFERENCE-STAGED".to_owned()],
        "reference carries the explicitly supplied resource: {media}"
    );
    assert_eq!(media["staged"], json!(true), "the staged reference is accounted as staged: {media}");
    // Without a staged reference the block is missing: no silent fallback to
    // sampling a fresh frame.
    let (no_reference, _times, _anchor, missing_media, missing) =
        run_sample_at_mode("reference", latest_window, false);
    assert!(no_reference.is_empty(), "no sampled frame may replace the reference: {missing_media}");
    assert!(
        missing.iter().any(|reason| reason.contains("no frame in the requested window")),
        "the missing reference is reported: {missing:?}"
    );
}

#[test]
fn sample_at_leading_zero_feed_source_keeps_event_history_and_reference_semantics() {
    let latest_window = FeedWindow {
        latest: Some(LatestWindow { count: 1, max_age_ms: 5_000 }),
        ..FeedWindow::default()
    };
    let range_window = FeedWindow {
        range_ms: Some([-150, 0]),
        fps: Some(10.0),
        ..FeedWindow::default()
    };
    let due = 11_200 * MS;
    // `event` with a non-canonical numeric id: the payload must stay anchored
    // at the event/deadline instant and never read the later latest frame.
    let (event_images, event_times, event_anchor, event_media, _) =
        run_sample_at_mode_with_source("event", latest_window.clone(), false, "feed:01");
    assert_eq!(event_anchor, due, "event keeps the scheduled anchor: {event_media}");
    assert_eq!(event_images.len(), 1, "event carries one image: {event_media}");
    assert!(
        event_times.iter().all(|time| *time <= due),
        "feed:01 sample_at=event must not see a frame captured after the event: {event_times:?} {event_media}"
    );
    // `history` with another equivalent spelling: the configured range anchored
    // at the event, several frames, none past the deadline.
    let (history_images, history_times, history_anchor, history_media, _) =
        run_sample_at_mode_with_source("history", range_window, false, "feed:001");
    assert_eq!(history_anchor, due, "history stays anchored at the event: {history_media}");
    assert_eq!(history_media["window"], json!("range_ms"), "{history_media}");
    assert!(
        history_media["unique"].as_u64().unwrap_or(0) >= 2
            && history_media["filled"].as_u64().unwrap_or(0) >= 2,
        "history carries the range's frames: {history_media}"
    );
    assert!(
        history_times.iter().all(|time| *time <= due),
        "feed:001 history is bounded by the event anchor: {history_times:?} {history_media}"
    );
    assert_ne!(history_images, event_images, "history is a range, not the event snapshot");
    // `reference` with a non-canonical id: only the explicitly staged image
    // reaches the payload, and without staging nothing is sampled in its place.
    let (staged, _times, anchor, media, _) =
        run_sample_at_mode_with_source("reference", latest_window.clone(), true, "feed:01");
    assert_eq!(anchor, due);
    assert_eq!(
        staged,
        vec!["data:image/jpeg;base64,REFERENCE-STAGED".to_owned()],
        "feed:01 reference carries only the staged resource: {media}"
    );
    assert_eq!(media["staged"], json!(true), "the staged reference is accounted as staged: {media}");
    let (no_reference, _times, _anchor, missing_media, missing) =
        run_sample_at_mode_with_source("reference", latest_window, false, "feed:0001");
    assert!(no_reference.is_empty(), "feed:0001 reference never falls back to sampling: {missing_media}");
    assert!(
        missing.iter().any(|reason| reason.contains("no frame in the requested window")),
        "the missing reference is reported: {missing:?}"
    );
}

// W4.6: interaction events reach the real glyph payload; authorization, ROI,
// DPR, scene and time filters keep other events out.
// ---------------------------------------------------------------------------

fn w46_user_input(fx: &mut Fixture, now: u64, mut payload: Value) -> bool {
    payload["type"] = json!("event");
    payload["kind"] = json!("user_input");
    let before = fx.host.preroll().recorded_interactions();
    fx.dev.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::UserInput,
        epoch: Some(fx.host.scene().epoch),
        revision: Some(fx.host.scene().revision),
        data: payload,
    }));
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(1));
        fx.host.step(now);
        if fx.host.preroll().recorded_interactions() > before {
            return true;
        }
    }
    false
}

fn w46_relative(event_at: u64, latest: u64) -> String {
    format!("{:+.3}s", (event_at as f64 - latest as f64) / 1e6)
}

fn w46_latest_us(text: &str) -> u64 {
    let start = text.find("captured_us=").expect("a captured_us in the annotation") + 12;
    let end = text[start..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(text.len(), |offset| start + offset);
    text[start..end].parse().expect("a numeric captured_us")
}

fn w46_b64(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in input.as_bytes() {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            other => panic!("unexpected base64 byte {other}"),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn w46_decode(url: &str, width: u32, height: u32) -> Vec<u8> {
    let payload = url
        .strip_prefix("data:image/jpeg;base64,")
        .expect("a JPEG data URL");
    let jpeg = w46_b64(payload);
    let pixels = codec::decode_jpeg(&jpeg, width, height).expect("the payload is a decodable JPEG");
    assert_eq!(pixels.len(), width as usize * height as usize * 4);
    pixels
}

fn w46_px(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn w46_is_red(pixel: [u8; 4]) -> bool {
    // JPEG chroma subsampling softens a one-pixel red ring; it stays clearly
    // red-dominant over the dark synthetic background.
    pixel[0] >= 90 && pixel[0] >= pixel[1].saturating_add(40) && pixel[0] >= pixel[2].saturating_add(30)
}

fn w46_is_green(pixel: [u8; 4]) -> bool {
    pixel[0] <= 80 && pixel[1] >= 150 && pixel[2] <= 90
}

fn w46_image_note(request: &ModelRequest) -> String {
    let content = last_user_content(request);
    let image = content
        .iter()
        .position(|part| part["type"] == "input_image")
        .expect("an image part");
    assert_eq!(content[image + 1]["type"], "input_text");
    content[image + 1]["text"].as_str().expect("annotation text").to_owned()
}

fn w46_voice_trigger(slot: usize, channel: &str) -> TriggerConfig {
    let mut voice = model_trigger_cfg(0, None, Vec::new());
    voice.source.kind = SourceKind::External;
    voice.source.at_ms = None;
    voice.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    voice.limits.budget.rpm_class = RpmClass::Voice;
    voice.limits.max_fires = Some(8);
    voice.limits.expires_at_us = Some(u64::MAX / 2);
    voice.input.blocks[0].text = format!("voice lane {slot}");
    voice
}

#[test]
fn w46_real_adapter_input_and_voice_events_reach_the_periodic_glyph_payload() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
        config.concurrency.admission = Some(hyperreactor_kernel::host::config::AdmissionConfig {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 10,
            concurrency: 4,
            voice_slots: 1,
        });
    });
    let voice_handle = fx.register(1, w46_voice_trigger(1, "voice"));
    assert!(fx.host.kernel_mut().bind_voice(voice_handle).is_some(), "voice lane binds");
    // raw and glyph together: the raw image must stay event-free and keep its
    // own ready entry, while the glyph image bakes the filtered events.
    let feed = feed_cfg(2, preroll_window(400, 10.0), &["raw", "glyph"]);
    let mut config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    config.input.blocks[0].text = "w46 periodic glyph".to_owned();
    let _main = fx.register(0, config);

    // A closed span from the trusted speech front end: [10.50 s, 10.60 s].
    let closed_start = NOW + 500 * MS;
    let closed_end = NOW + 600 * MS;
    fx.step_until(closed_end);
    fx.host.note_voice_activity(closed_start, Some(closed_end));

    // A real voice Trigger delivery starts an ongoing span at 10.70 s.
    let voice_at = NOW + 700 * MS;
    fx.step_until(voice_at);
    assert_eq!(
        fx.host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "voice".to_owned() },
            fx.clock.now()
        ),
        1,
        "the voice delivery reaches its voice Trigger"
    );

    // Real adapter user_input, polled through the host's device pump.
    let click_at = NOW + 900 * MS;
    fx.step_until(click_at);
    assert!(w46_user_input(
        &mut fx,
        click_at,
        json!({"input": "pointerdown", "button": 0, "x": 40, "y": 20, "key": null}),
    ), "the host polls the left pointer-down");
    // A right-button pointer-down is not the left-click glyph.
    assert!(!w46_user_input(
        &mut fx,
        click_at,
        json!({"input": "pointerdown", "button": 2, "x": 5, "y": 5, "key": null}),
    ), "a right-button pointer-down is not recorded as the left-click glyph");
    // Wheel is not an interaction glyph.
    assert!(!w46_user_input(
        &mut fx,
        click_at,
        json!({"input": "wheel", "button": null, "x": 8, "y": 8, "key": null}),
    ), "a wheel event is not recorded as a glyph");
    let key_at = NOW + 910 * MS;
    fx.step_until(key_at);
    assert!(w46_user_input(
        &mut fx,
        key_at,
        json!({"input": "keydown", "key": "Enter", "button": null, "x": null, "y": null}),
    ), "the host polls the keydown");

    let block = fx.wait_block(due, 500).expect("the periodic glyph block is prepared");
    assert!(fx.clock.now() < due);
    assert_eq!(block.image_formats, vec!["raw".to_owned(), "glyph".to_owned()]);
    assert_ne!(block.interaction, 0, "the glyph block carries an interaction fingerprint");
    let raw = &block.images[0];
    assert_eq!(raw.annotations.len(), 1, "the raw image carries no interaction overlay: {:?}", raw.annotations);
    assert_eq!(raw.annotations[0].kind, "base");
    assert!(raw.annotations[0].clickable);
    let image = &block.images[1];
    assert_eq!((image.width, image.height), (64, 48));
    let latest = w46_latest_us(&image.annotations[0].label);
    assert_eq!(latest, due - 50 * MS, "the latest prepared frame is 50 ms before the deadline");

    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["base", "glyph_voice", "glyph_voice", "glyph_click", "glyph_key"],
        "event order by time, no right-click and no wheel: {:?}",
        image.annotations
    );
    assert!(image.annotations[0].clickable);
    assert!(image.annotations[1..].iter().all(|note| !note.clickable), "overlays are not UI targets");
    let click = &image.annotations[3];
    assert_eq!(click.label, format!("left click at (40,20) {}", w46_relative(click_at, latest)));
    assert_eq!((click.bbox.unwrap().desktop(0, 0).unwrap(), click.bbox.unwrap().dimensions()), ((33, 13), (15, 15)));
    let key = &image.annotations[4];
    assert_eq!(key.label, format!("key \"Enter\" at (40,20) {}", w46_relative(key_at, latest)));
    // At x=40 the badge would overflow the 64 px frame, so it flips to
    // max(0, 40 - 12 - 45) = 0.
    assert_eq!((key.bbox.unwrap().desktop(0, 0).unwrap(), key.bbox.unwrap().dimensions()), ((0, 15), (45, 11)));
    let closed = &image.annotations[1];
    assert_eq!(
        closed.label,
        format!(
            "voice {} to {} (frame is at +0.000s)",
            w46_relative(closed_start, latest),
            w46_relative(closed_end, latest)
        )
    );
    assert_eq!((closed.bbox.unwrap().desktop(0, 0).unwrap(), closed.bbox.unwrap().dimensions()), ((35, 0), (7, 3)));
    let open = &image.annotations[2];
    assert_eq!(
        open.label,
        format!("voice {} to now (frame is at +0.000s)", w46_relative(voice_at, latest))
    );
    assert_eq!((open.bbox.unwrap().desktop(0, 0).unwrap(), open.bbox.unwrap().dimensions()), ((48, 0), (16, 3)));

    // Pixels of the encoded block: red click ring, white-on-black key badge,
    // green voice segments over the idle grey bar, white now-line at right.
    assert_eq!(w46_px(&image.pixels, 64, 45, 20), [255, 0, 0, 255]);
    assert_ne!(w46_px(&image.pixels, 64, 40, 20), [255, 0, 0, 255], "ring is hollow");
    assert_eq!(w46_px(&image.pixels, 64, 0, 15), [0, 0, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 44, 25), [0, 0, 0, 255]);
    assert!(
        (15..26).any(|y| (0..45).any(|x| w46_px(&image.pixels, 64, x, y) == [255, 255, 255, 255])),
        "the key badge carries white text on its black plate"
    );
    assert_eq!(w46_px(&image.pixels, 64, 37, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 43, 1), [48, 48, 48, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 50, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 63, 1), [255, 255, 255, 255]);

    assert!(fx.fire_round(due, 400), "the main round ends");
    let requests = fx.transport.requests();
    let main = requests
        .iter()
        .find(|request| !content_images(request).is_empty())
        .expect("the glyph round sends an image");
    let images = content_images(main);
    assert_eq!(images.len(), 2, "raw and glyph both reach the request in config order");
    assert_eq!(images[0], expected_url(&raw.pixels, 64, 48, 90), "raw keeps the plain frame bytes");
    assert_eq!(
        images[1],
        expected_url(&image.pixels, 64, 48, 90),
        "the glyph entry carries exactly the event-baked JPEG"
    );
    let content = last_user_content(main);
    let image_positions: Vec<usize> = content
        .iter()
        .enumerate()
        .filter(|(_, part)| part["type"] == "input_image")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(image_positions, vec![1, 3]);
    let raw_note = content[2]["text"].as_str().expect("raw annotation text");
    assert!(raw_note.contains("kind=base clickable=true") && !raw_note.contains("glyph_click") && !raw_note.contains("glyph_key"), "{raw_note}");
    let note = content[4]["text"].as_str().expect("glyph annotation text").to_owned();
    assert!(note.contains("metadata, not interface text") && note.contains("clickable=false are overlays"), "{note}");
    assert!(note.contains(&format!("kind=glyph_click clickable=false bbox=x=33 y=13 w=15 h=15 label=left click at (40,20) {}", w46_relative(click_at, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_key clickable=false bbox=x=0 y=15 w=45 h=11 label=key \"Enter\" at (40,20) {}", w46_relative(key_at, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=35 y=0 w=7 h=3 label=voice {} to {}", w46_relative(closed_start, latest), w46_relative(closed_end, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=48 y=0 w=16 h=3 label=voice {} to now", w46_relative(voice_at, latest))), "{note}");
    assert!(!note.contains("glyph_hover") && !note.contains("glyph_double_click"));
    assert!(note.lines().skip(1).filter(|line| line.contains("kind=base ")).all(|line| line.contains("clickable=true")));
    assert!(note.lines().skip(1).filter(|line| !line.contains("kind=base ")).all(|line| line.contains("clickable=false")));

    // Decode the JPEG of the final request and verify the glyph pixels survived.
    let decoded = w46_decode(&images[1], 64, 48);
    assert!(w46_is_red(w46_px(&decoded, 64, 45, 20)), "click ring in decoded payload: {:?}", w46_px(&decoded, 64, 45, 20));
    assert!(w46_is_green(w46_px(&decoded, 64, 37, 1)), "closed voice span in decoded payload");
    assert!(w46_is_green(w46_px(&decoded, 64, 50, 1)), "ongoing voice span in decoded payload");
    assert!(decoded.chunks_exact(4).all(|pixel| pixel[3] == 255));
    assert!(fx.host.preroll().ready_stats().hits >= 2, "raw and the event-baked glyph both hit their ready keys");
    assert_eq!(fx.host.image_url_calls(), 0, "no post-trigger JPEG encode for the prepared raw or glyph image");
}

#[test]
fn w46_real_events_reach_the_live_glyph_payload_of_a_timer_round() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_latest(1, 2, 1_000, &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 live glyph".to_owned();
    let _handle = fx.register(0, config);

    let closed_start = NOW + 500 * MS;
    let closed_end = NOW + 600 * MS;
    fx.step_until(closed_end);
    fx.host.note_voice_activity(closed_start, Some(closed_end));
    let click_at = NOW + 850 * MS;
    fx.step_until(click_at);
    assert!(w46_user_input(&mut fx, click_at, json!({"input": "pointerdown", "button": 0, "x": 16, "y": 12})));
    let key_at = NOW + 860 * MS;
    fx.step_until(key_at);
    assert!(w46_user_input(&mut fx, key_at, json!({"input": "keydown", "key": "Enter", "x": null, "y": null})));

    fx.step_until(due + 20 * MS);
    assert!(fx.settle(300), "the live glyph round ends");
    let requests = fx.transport.requests();
    let main = requests
        .iter()
        .find(|request| !content_images(request).is_empty())
        .expect("the live round sends a glyph image");
    assert_eq!(content_images(main).len(), 1);
    let note = w46_image_note(main);
    let latest = w46_latest_us(&note);
    assert!(latest <= due && latest + 1_000 * MS > due - 100 * MS, "the latest live frame is fresh: {latest}");
    assert!(
        note.contains(&format!("kind=glyph_click clickable=false bbox=x=9 y=5 w=15 h=15 label=left click at (16,12) {}", w46_relative(click_at, latest))),
        "{note}"
    );
    assert!(
        note.contains(&format!("kind=glyph_key clickable=false bbox=x=0 y=7 w=45 h=11 label=key \"Enter\" at (16,12) {}", w46_relative(key_at, latest))),
        "{note}"
    );
    assert!(note.contains("kind=glyph_voice clickable=false"), "{note}");
    assert!(note.contains(&format!("label=voice {} to {}", w46_relative(closed_start, latest), w46_relative(closed_end, latest))), "{note}");
    assert!(note.lines().skip(1).filter(|line| !line.contains("kind=base ")).all(|line| line.contains("clickable=false")));

    let decoded = w46_decode(&content_images(main)[0], 64, 48);
    // The key badge covers the ring's right side; its bottom arc at (16,19)
    // is outside the badge plate and must still be red.
    assert!(w46_is_red(w46_px(&decoded, 64, 16, 19)), "live path click ring: {:?}", w46_px(&decoded, 64, 16, 19));
    let window_start = latest - 1_000 * MS;
    let voice_x = ((closed_start - window_start) as u128 * 64 / 1_000_000) as u32 + 1;
    assert!(w46_is_green(w46_px(&decoded, 64, voice_x, 1)), "live path voice span at x={voice_x}: {:?}", w46_px(&decoded, 64, voice_x, 1));
    assert!(decoded.chunks_exact(4).all(|pixel| pixel[3] == 255));
}

#[test]
fn w46_events_are_mapped_to_each_roi_frame_at_dpr_two_and_unauthorized_trigger_gets_none() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_scene_tune(scene_with(128, 96, 2.0), DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let mut feed_a = feed_with_roi(1, (0, 0, 64, 48), preroll_window(400, 10.0), &["glyph"]);
    feed_a.scale = hyperreactor_kernel::contract::config::Scale::Device;
    let mut feed_b = feed_with_roi(2, (64, 0, 64, 48), preroll_window(400, 10.0), &["glyph"]);
    feed_b.scale = hyperreactor_kernel::contract::config::Scale::Device;
    let mut config_a = model_trigger_cfg(due_ms, Some(1_000), vec![feed_a]);
    config_a.input.blocks[0].text = "view A".to_owned();
    let handle_a = fx.register(0, config_a);
    let mut config_b = model_trigger_cfg(due_ms, Some(1_000), vec![feed_b]);
    config_b.input.blocks[0].text = "view B".to_owned();
    let handle_b = fx.register(1, config_b);
    // C has capture feeds and an LLM target but no VIEW right at all.
    let mut feed_c = feed_with_roi(3, (0, 0, 128, 96), preroll_window(400, 10.0), &["glyph"]);
    feed_c.scale = hyperreactor_kernel::contract::config::Scale::Device;
    let mut config_c = model_trigger_cfg(due_ms, Some(1_000), vec![feed_c]);
    config_c.input.blocks[0].text = "view C secret".to_owned();
    let rights_without_view = Rights::FIRE | Rights::COMMIT | Rights::INFERENCE | Rights::SIGNAL | Rights::RUN
        | Rights::REVOKE | Rights::RENEW | Rights::CONDITION | Rights::MESSAGE | Rights::FREQUENCY
        | Rights::CAPTURE | Rights::DELEGATE_FRAME;
    let handle_c = fx
        .host
        .register(2, Ring::Reactor, rights_without_view, Arc::new(config_c), NOW)
        .expect("the unauthorized Trigger registers");
    assert!(!fx.host.kernel().permits(handle_c, Rights::VIEW));

    let voice_start = NOW + 500 * MS;
    let voice_end = NOW + 600 * MS;
    fx.step_until(voice_end);
    fx.host.note_voice_activity(voice_start, Some(voice_end));
    // Feed ROIs are physical pixels; at dpr 2 they cover CSS x 0..32 (A) and
    // 32..64 (B), y 0..24. Click inside A only, then a key anchored at that
    // pointer: A sees both.
    let click_a = NOW + 900 * MS;
    fx.step_until(click_a);
    assert!(w46_user_input(&mut fx, click_a, json!({"input": "pointerdown", "button": 0, "x": 20, "y": 12})));
    let key_a = NOW + 910 * MS;
    fx.step_until(key_a);
    assert!(w46_user_input(&mut fx, key_a, json!({"input": "keydown", "key": "Enter", "x": null, "y": null})));
    // Click inside B only: B sees this click, never A's click or key.
    let click_b = NOW + 940 * MS;
    fx.step_until(click_b);
    assert!(w46_user_input(&mut fx, click_b, json!({"input": "pointerdown", "button": 0, "x": 40, "y": 12})));

    assert!(fx.fire_round(due, 500), "both authorized rounds end");
    let requests = fx.transport.requests();
    assert!(requests.iter().all(|request| !content_texts(request).iter().any(|text| text.contains("view C secret"))), "C never reaches a model request");
    assert!(fx.host.preroll().prepared().iter().all(|block| block.trigger != handle_c));
    let request_a = requests
        .iter()
        .find(|request| !content_images(request).is_empty() && content_texts(request).iter().any(|text| text.contains("view A")))
        .expect("A's request");
    let request_b = requests
        .iter()
        .find(|request| !content_images(request).is_empty() && content_texts(request).iter().any(|text| text.contains("view B")))
        .expect("B's request");
    let note_a = w46_image_note(request_a);
    let note_b = w46_image_note(request_b);
    let latest = w46_latest_us(&note_a);
    assert_eq!(latest, w46_latest_us(&note_b));
    assert_eq!(latest, due - 50 * MS);
    // A: CSS (20,12) at dpr 2, physical ROI origin (0,0) -> image (40,24).
    assert!(note_a.contains(&format!("kind=glyph_click clickable=false bbox=x=33 y=17 w=15 h=15 label=left click at (40,24) {}", w46_relative(click_a, latest))), "{note_a}");
    // Key badge would overflow right; it flips to max(0, 40-12-45) = 0.
    assert!(note_a.contains(&format!("kind=glyph_key clickable=false bbox=x=0 y=19 w=45 h=11 label=key \"Enter\" at (40,24) {}", w46_relative(key_a, latest))), "{note_a}");
    assert!(note_a.contains(&format!("kind=glyph_voice clickable=false bbox=x=35 y=0 w=7 h=3 label=voice {} to {}", w46_relative(voice_start, latest), w46_relative(voice_end, latest))), "{note_a}");
    assert!(!note_a.contains("left click at (16,24)"), "A has no event from B's region");
    // B: CSS (40,12) at dpr 2, physical ROI origin (64,0) -> image (16,24).
    assert!(note_b.contains(&format!("kind=glyph_click clickable=false bbox=x=9 y=17 w=15 h=15 label=left click at (16,24) {}", w46_relative(click_b, latest))), "{note_b}");
    assert!(!note_b.contains("glyph_key"), "the key anchored outside B's ROI is not leaked into B: {note_b}");
    assert!(!note_b.contains("(40,24)"), "A's click never appears in B's payload: {note_b}");
    assert!(note_b.contains(&format!("kind=glyph_voice clickable=false bbox=x=35 y=0 w=7 h=3 label=voice {} to {}", w46_relative(voice_start, latest), w46_relative(voice_end, latest))), "{note_b}");
    assert!(note_a.lines().skip(1).filter(|line| !line.contains("kind=base ")).all(|line| line.contains("clickable=false")));
    assert!(note_b.lines().skip(1).filter(|line| !line.contains("kind=base ")).all(|line| line.contains("clickable=false")));

    let a = w46_decode(&content_images(request_a)[0], 64, 48);
    let b = w46_decode(&content_images(request_b)[0], 64, 48);
    assert!(w46_is_red(w46_px(&a, 64, 45, 24)), "A ring at mapped (40,24): {:?}", w46_px(&a, 64, 45, 24));
    assert!(w46_is_red(w46_px(&b, 64, 21, 24)), "B ring at mapped (16,24): {:?}", w46_px(&b, 64, 21, 24));
    assert!(w46_is_green(w46_px(&a, 64, 37, 1)) && w46_is_green(w46_px(&b, 64, 37, 1)), "both authorized readers see the voice span");
    let _ = (handle_a, handle_b);
}

#[test]
fn w46_events_older_than_the_glyph_window_are_not_baked_or_sent() {
    let due_ms = 12_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    config.input.blocks[0].text = "w46 stale events".to_owned();
    let _handle = fx.register(0, config);
    let stale_click = NOW + 900 * MS; // latest frame will be 11.95 s: age 1.05 s > 1 s
    fx.step_until(stale_click);
    assert!(w46_user_input(&mut fx, stale_click, json!({"input": "pointerdown", "button": 0, "x": 20, "y": 10})));
    fx.step_until(NOW + 920 * MS);
    assert!(w46_user_input(&mut fx, NOW + 920 * MS, json!({"input": "keydown", "key": "x", "x": null, "y": null})));

    let block = fx.wait_block(due, 800).expect("the stale-event glyph block is prepared");
    let image = &block.images[0];
    assert_eq!(image.annotations.len(), 1, "only the base annotation remains: {:?}", image.annotations);
    assert_eq!(image.annotations[0].kind, "base");
    assert!(image.annotations[0].clickable);
    let latest_id = *block.frames.last().expect("a frame");
    let latest = fx
        .host
        .preroll()
        .timeline()
        .frames()
        .find(|frame| frame.id == latest_id)
        .expect("the latest selected frame is retained");
    let source = codec::rgba8(latest).expect("synthetic raw frame").into_owned();
    assert!(
        image.pixels.chunks_exact(4).zip(source.chunks_exact(4)).all(|(out, src)| out[..3] == src[..3] && out[3] == 255),
        "no stale glyph changed any pixel; the glyph canvas makes alpha opaque"
    );

    assert!(fx.fire_round(due, 400));
    let requests = fx.transport.requests();
    let main = requests
        .iter()
        .find(|request| !content_images(request).is_empty())
        .expect("the glyph round sends an image");
    let note = w46_image_note(main);
    assert!(note.contains("kind=base clickable=true"));
    assert!(!note.contains("glyph_click") && !note.contains("glyph_key") && !note.contains("glyph_voice"), "{note}");
    let opaque: Vec<u8> = source
        .chunks_exact(4)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect();
    assert_eq!(content_images(main)[0], expected_url(&opaque, 64, 48, 90));
}

#[test]
fn w46_interactions_do_not_cross_a_scene_change_and_new_scene_events_do() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 scene change".to_owned();
    let _old_handle = fx.register(0, config);
    let old_generation = fx.host.scene().generation;

    // Click in the first scene at 10.90 s.
    let old_click = NOW + 900 * MS;
    fx.step_until(old_click);
    assert!(w46_user_input(&mut fx, old_click, json!({"input": "pointerdown", "button": 0, "x": 20, "y": 12})));

    // Navigate at 10.925 s: a new scene generation invalidates prepared work
    // and drops input observed in the old scene.
    fx.step_until(NOW + 925 * MS);
    fx.dev.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Navigation,
        epoch: Some(2),
        revision: Some(2),
        data: json!({"type": "event", "kind": "navigation", "url": "https://example.com/next"}),
    }));
    let mut navigated = false;
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(1));
        fx.host.step(fx.clock.now());
        if fx.host.scene().generation > old_generation {
            navigated = true;
            break;
        }
    }
    assert!(navigated, "the adapter navigation event reached the host");
    assert!(fx.host.scene().generation > old_generation, "the scene generation moved");
    assert_eq!(fx.host.preroll().recorded_interactions(), 0, "old-scene input was dropped on invalidation");

    // A fresh Trigger in the new scene prepares its own block; the old block
    // was invalidated and cannot be reused.
    let second_due_ms = 11_600;
    let second_due = second_due_ms * MS;
    let mut new_config = model_trigger_cfg(second_due_ms, None, vec![feed_cfg(1, preroll_window(400, 10.0), &["glyph"])]);
    new_config.input.blocks[0].text = "w46 new scene".to_owned();
    let new_handle = fx
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(new_config), fx.clock.now())
        .expect("the new-scene Trigger registers");

    // A real click in the new scene at 11.30 s is inside the glyph window of
    // the 11.60 s round and must be drawn at its new-scene coordinates.
    let new_click = NOW + 1_300 * MS;
    fx.step_until(new_click);
    assert_eq!((fx.host.scene().epoch, fx.host.scene().revision), (2, 2));
    let generation = fx.host.scene().generation;
    // A delayed event from the first document arrives in the same glyph
    // window. The following fresh event is also a fence for the device queue.
    fx.dev.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::UserInput,
        epoch: Some(1),
        revision: Some(1),
        data: json!({"type":"event", "kind":"user_input", "input":"pointerdown", "button":0, "x":20, "y":12}),
    }));
    assert!(w46_user_input(&mut fx, new_click, json!({"input": "pointerdown", "button": 0, "x": 25, "y": 15})));
    assert_eq!(fx.host.scene().generation, generation);
    assert_eq!(fx.host.preroll().recorded_interactions(), 1);

    let block = fx.wait_block(second_due, 1_200).unwrap_or_else(|| {
        panic!(
            "the new scene's block is prepared: prepared={:?}, planned={}, dropped={:?}, missing={:?}, requests={}, started={:?}",
            fx.host.preroll().prepared().iter().map(|b| (b.deadline_us, b.scene_generation, b.trigger)).collect::<Vec<_>>(),
            fx.host.preroll().planned(),
            event_json(&fx.events(EventKind::FrameDropped)),
            event_json(&fx.events(EventKind::FrameMissing)),
            fx.transport.requests().len(),
            event_json(&fx.events(EventKind::RoundStarted)),
        )
    });
    assert_eq!(block.trigger, new_handle);
    assert_eq!(block.scene_generation, fx.host.scene().generation, "the block belongs to the new scene");
    let image = &block.images[0];
    let latest = w46_latest_us(&image.annotations[0].label);
    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(kinds, vec!["base", "glyph_click"], "only the new-scene click is baked: {:?}", image.annotations);
    let click = &image.annotations[1];
    assert_eq!(click.label, format!("left click at (25,15) {}", w46_relative(new_click, latest)));
    assert!(!click.clickable);
    assert_eq!(w46_px(&image.pixels, 64, 30, 15), [255, 0, 0, 255]);
    assert_ne!(w46_px(&image.pixels, 64, 27, 12), [255, 0, 0, 255], "the old click at (20,12) is not drawn");

    assert!(fx.fire_round(second_due, 500));
    let requests = fx.transport.requests();
    let new_request = requests
        .iter()
        .find(|request| !content_images(request).is_empty() && content_texts(request).iter().any(|text| text.contains("w46 new scene")))
        .expect("the new-scene round carries an image");
    // No image-bearing request, whatever Trigger it came from, may carry the
    // old-scene click coordinates or its glyph annotation.
    for request in requests.iter().filter(|request| !content_images(request).is_empty()) {
        let text = content_texts(request).join("\n");
        if text.contains("w46 new scene") {
            continue;
        }
        assert!(!text.contains("(20,12)") && !text.contains("glyph_click"), "old-scene click leaked: {text}");
    }
    let note = w46_image_note(new_request);
    assert!(note.contains(&format!("kind=glyph_click clickable=false bbox=x=18 y=8 w=15 h=15 label=left click at (25,15) {}", w46_relative(new_click, latest))), "{note}");
    assert!(!note.contains("(20,12)"), "the old-scene click never reaches the request: {note}");
    assert_eq!(content_images(new_request)[0], expected_url(&image.pixels, 64, 48, 90));
}

#[test]
fn w46_ongoing_voice_span_is_closed_by_a_later_explicit_closed_span() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 voice open then closed".to_owned();
    let _handle = fx.register(0, config);

    // B1: an ongoing span [10.70, None) is followed by an explicitly closed
    // span [10.80, 10.90]. The later voice event closes the ongoing span at
    // its own start (10.80); it must not stay open until the frame time.
    let open_at = NOW + 700 * MS;
    fx.step_until(open_at);
    fx.host.note_voice_activity(open_at, None);
    let closed_start = NOW + 800 * MS;
    let closed_end = NOW + 900 * MS;
    fx.step_until(closed_end);
    fx.host.note_voice_activity(closed_start, Some(closed_end));

    let block = fx.wait_block(due, 500).expect("the voice block is prepared");
    let image = &block.images[0];
    let latest = w46_latest_us(&image.annotations[0].label);
    assert_eq!(latest, due - 50 * MS);
    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(kinds, vec!["base", "glyph_voice", "glyph_voice"], "{:?}", image.annotations);
    assert!(image.annotations[0].clickable);
    assert!(image.annotations[1..].iter().all(|note| !note.clickable));
    let first = &image.annotations[1];
    assert_eq!(
        first.label,
        format!(
            "voice {} to {} (frame is at +0.000s)",
            w46_relative(open_at, latest),
            w46_relative(closed_start, latest)
        ),
        "the ongoing span closes at the next voice event, not at the frame time"
    );
    assert!(!first.label.contains("to now"), "closed span must not stay ongoing: {}", first.label);
    assert_eq!((first.bbox.unwrap().desktop(0, 0).unwrap(), first.bbox.unwrap().dimensions()), ((48, 0), (7, 3)));
    let second = &image.annotations[2];
    assert_eq!(
        second.label,
        format!(
            "voice {} to {} (frame is at +0.000s)",
            w46_relative(closed_start, latest),
            w46_relative(closed_end, latest)
        )
    );
    assert_eq!((second.bbox.unwrap().desktop(0, 0).unwrap(), second.bbox.unwrap().dimensions()), ((54, 0), (7, 3)));

    // Only the two closed spans are green; the rest of the bar is idle grey
    // and the rightmost column is the white capture-time tick.
    assert_eq!(w46_px(&image.pixels, 64, 47, 1), [48, 48, 48, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 50, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 56, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 62, 1), [48, 48, 48, 255], "the earlier ongoing span was not stretched to the frame time");
    assert_eq!(w46_px(&image.pixels, 64, 63, 1), [255, 255, 255, 255]);

    assert!(fx.fire_round(due, 400), "the glyph round ends");
    let requests = fx.transport.requests();
    let main = requests
        .iter()
        .find(|request| !content_images(request).is_empty())
        .expect("the glyph round sends an image");
    assert_eq!(content_images(main)[0], expected_url(&image.pixels, 64, 48, 90));
    let note = w46_image_note(main);
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=48 y=0 w=7 h=3 label=voice {} to {}", w46_relative(open_at, latest), w46_relative(closed_start, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=54 y=0 w=7 h=3 label=voice {} to {}", w46_relative(closed_start, latest), w46_relative(closed_end, latest))), "{note}");
    assert!(!note.contains("to now"), "no closed span is reported as ongoing: {note}");
}

#[test]
fn w46_out_of_order_ongoing_voice_starts_close_at_the_next_later_voice_event() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 out of order ongoing voice".to_owned();
    let _handle = fx.register(0, config);

    // E1: a newer ongoing span [10.80, None) is recorded first. An older
    // ongoing start [10.70, None) arrives late, out of order. A later voice
    // event at 10.90 closes the newer span at 10.90; the late 10.70 span
    // closes at the next already-recorded voice event 10.80. Only the
    // newest 10.90 span may stay ongoing (to now).
    let later_open = NOW + 800 * MS;
    let earlier_open = NOW + 700 * MS;
    fx.step_until(later_open);
    fx.host.note_voice_activity(later_open, None);
    fx.host.note_voice_activity(earlier_open, None);
    let newest_open = NOW + 900 * MS;
    fx.step_until(newest_open);
    fx.host.note_voice_activity(newest_open, None);

    let block = fx.wait_block(due, 500).expect("the out-of-order ongoing voice block is prepared");
    let image = &block.images[0];
    let latest = w46_latest_us(&image.annotations[0].label);
    assert_eq!(latest, due - 50 * MS);
    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(kinds, vec!["base", "glyph_voice", "glyph_voice", "glyph_voice"], "{:?}", image.annotations);
    assert!(image.annotations[0].clickable);
    assert!(image.annotations[1..].iter().all(|note| !note.clickable));
    let first = &image.annotations[1];
    assert_eq!(
        first.label,
        format!(
            "voice {} to {} (frame is at +0.000s)",
            w46_relative(earlier_open, latest),
            w46_relative(later_open, latest)
        ),
        "the late 10.70 span closes at the next voice event 10.80: {}", first.label
    );
    assert_eq!((first.bbox.unwrap().desktop(0, 0).unwrap(), first.bbox.unwrap().dimensions()), ((48, 0), (7, 3)));
    let second = &image.annotations[2];
    assert_eq!(
        second.label,
        format!(
            "voice {} to {} (frame is at +0.000s)",
            w46_relative(later_open, latest),
            w46_relative(newest_open, latest)
        ),
        "the later 10.80 span closes at the next voice event 10.90, not to now: {}", second.label
    );
    assert_eq!((second.bbox.unwrap().desktop(0, 0).unwrap(), second.bbox.unwrap().dimensions()), ((54, 0), (7, 3)));
    let newest = &image.annotations[3];
    assert_eq!(
        newest.label,
        format!("voice {} to now (frame is at +0.000s)", w46_relative(newest_open, latest)),
        "only the newest 10.90 span stays ongoing: {}", newest.label
    );
    assert_eq!((newest.bbox.unwrap().desktop(0, 0).unwrap(), newest.bbox.unwrap().dimensions()), ((60, 0), (4, 3)));
    assert_eq!(
        image.annotations[1..].iter().filter(|note| note.label.contains("to now")).count(),
        1,
        "there is exactly one ongoing span (the newest), no stale 10.70/10.80 to now: {:?}", image.annotations
    );
    // Both closed derived spans are green (10.70-10.80 and 10.80-10.90),
    // then the newest ongoing span 10.90-now is green and the tick is white.
    assert_eq!(w46_px(&image.pixels, 64, 47, 1), [48, 48, 48, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 50, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 56, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 62, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 63, 1), [255, 255, 255, 255]);

    assert!(fx.fire_round(due, 400), "the glyph round ends");
    let requests = fx.transport.requests();
    let main = requests
        .iter()
        .find(|request| !content_images(request).is_empty())
        .expect("the glyph round sends an image");
    assert_eq!(content_images(main)[0], expected_url(&image.pixels, 64, 48, 90));
    let note = w46_image_note(main);
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=48 y=0 w=7 h=3 label=voice {} to {}", w46_relative(earlier_open, latest), w46_relative(later_open, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=54 y=0 w=7 h=3 label=voice {} to {}", w46_relative(later_open, latest), w46_relative(newest_open, latest))), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=60 y=0 w=4 h=3 label=voice {} to now", w46_relative(newest_open, latest))), "{note}");
    assert_eq!(note.matches("to now").count(), 1, "the single to now belongs to newest_open: {note}");
    assert!(!note.contains(&format!("label=voice {} to now", w46_relative(later_open, latest))), "no stale 10.80 to now: {note}");
    assert!(!note.contains(&format!("label=voice {} to now", w46_relative(earlier_open, latest))), "no stale 10.70 to now: {note}");
}

#[test]
fn w46_capacity_eviction_by_non_voice_recomputes_derived_voice_boundary_to_now() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 capacity eviction boundary removed".to_owned();
    let _handle = fx.register(0, config);
    let generation = fx.host.scene().generation;
    let later_open = NOW + 800 * MS;
    let earlier_open = NOW + 700 * MS;
    fx.step_until(later_open);
    // Insertion order: V(10.8) first, O(10.7) second; V is the deque front.
    fx.host.note_voice_activity(later_open, None);
    fx.host.note_voice_activity(earlier_open, None);
    let filler = adapter::Event {
        kind: adapter::EventKind::UserInput,
        epoch: Some(1),
        revision: Some(1),
        data: json!({"type":"event","kind":"user_input","input":"keydown","key":"K","button":null,"x":null,"y":null}),
    };
    for index in 0..4094u64 {
        fx.host.preroll_mut().record_device_event(1_000_000 + index, generation, &filler);
    }
    assert_eq!(fx.host.preroll().recorded_interactions(), 4096, "2 voice + 4094 non-voice fills the bounded log");
    // A public non-Voice insertion at capacity evicts V(10.8). The retained
    // O(10.7) has no later retained Voice boundary, so it must be ongoing again.
    fx.host.preroll_mut().record_device_event(1_100_000, generation, &filler);
    assert_eq!(fx.host.preroll().recorded_interactions(), 4096);
    let block = fx.wait_block(due, 800).expect("the glyph block is prepared after eviction");
    let image = &block.images[0];
    let latest = w46_latest_us(&image.annotations[0].label);
    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(kinds, vec!["base", "glyph_voice"], "only O(10.7) remains after V(10.8) was evicted: {:?}", image.annotations);
    let voice = &image.annotations[1];
    let expected_to_now = format!("voice {} to now (frame is at +0.000s)", w46_relative(earlier_open, latest));
    assert_eq!(voice.label, expected_to_now, "after its closing boundary was evicted, O must recompute to None/to now");
    assert_eq!((voice.bbox.unwrap().desktop(0, 0).unwrap(), voice.bbox.unwrap().dimensions()), ((48, 0), (16, 3)));
    assert_eq!(w46_px(&image.pixels, 64, 47, 1), [48, 48, 48, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 50, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 62, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 63, 1), [255, 255, 255, 255]);
    assert!(fx.fire_round(due, 400), "the glyph round ends");
    let requests = fx.transport.requests();
    let main = requests.iter().find(|request| !content_images(request).is_empty()).expect("the glyph round sends an image");
    assert_eq!(content_images(main)[0], expected_url(&image.pixels, 64, 48, 90));
    let note = w46_image_note(main);
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=48 y=0 w=16 h=3 label={expected_to_now}")), "{note}");
    assert!(!note.contains("to -0.150s"), "the evicted V(10.8) boundary must not survive: {note}");
}

#[test]
fn w46_capacity_eviction_by_non_voice_recomputes_to_the_next_retained_voice_boundary() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 80;
    });
    let feed = feed_cfg(1, preroll_window(400, 10.0), &["glyph"]);
    let mut config = model_trigger_cfg(due_ms, None, vec![feed]);
    config.input.blocks[0].text = "w46 capacity eviction surviving boundary".to_owned();
    let _handle = fx.register(0, config);
    let generation = fx.host.scene().generation;
    let (at107, at108, at109) = (NOW + 700 * MS, NOW + 800 * MS, NOW + 900 * MS);
    fx.step_until(at108);
    // Insertion order: V(10.8), O(10.7 late), then W(10.9). V is the oldest.
    fx.host.note_voice_activity(at108, None);
    fx.host.note_voice_activity(at107, None);
    fx.step_until(at109);
    fx.host.note_voice_activity(at109, None);
    let filler = adapter::Event {
        kind: adapter::EventKind::UserInput,
        epoch: Some(1),
        revision: Some(1),
        data: json!({"type":"event","kind":"user_input","input":"keydown","key":"K","button":null,"x":null,"y":null}),
    };
    for index in 0..4093u64 {
        fx.host.preroll_mut().record_device_event(1_000_000 + index, generation, &filler);
    }
    assert_eq!(fx.host.preroll().recorded_interactions(), 4096, "3 voice + 4093 non-voice fills the bounded log");
    // Non-Voice insert evicts V(10.8). W(10.9) is still retained, so it is
    // O(10.7)'s next boundary, not the evicted V(10.8).
    fx.host.preroll_mut().record_device_event(1_100_000, generation, &filler);
    assert_eq!(fx.host.preroll().recorded_interactions(), 4096);
    let block = fx.wait_block(due, 800).expect("the glyph block is prepared after eviction");
    let image = &block.images[0];
    let latest = w46_latest_us(&image.annotations[0].label);
    let kinds: Vec<&str> = image.annotations.iter().map(|note| note.kind.as_str()).collect();
    assert_eq!(kinds, vec!["base", "glyph_voice", "glyph_voice"], "O(10.7) and W(10.9) survive: {:?}", image.annotations);
    let o_expected = format!("voice {} to {} (frame is at +0.000s)", w46_relative(at107, latest), w46_relative(at109, latest));
    let w_expected = format!("voice {} to now (frame is at +0.000s)", w46_relative(at109, latest));
    assert_eq!(image.annotations[1].label, o_expected, "O closes at W(10.9), the next retained Voice boundary");
    assert_eq!((image.annotations[1].bbox.unwrap().desktop(0, 0).unwrap(), image.annotations[1].bbox.unwrap().dimensions()), ((48, 0), (13, 3)));
    assert_eq!(image.annotations[2].label, w_expected, "only W(10.9) stays ongoing");
    assert_eq!((image.annotations[2].bbox.unwrap().desktop(0, 0).unwrap(), image.annotations[2].bbox.unwrap().dimensions()), ((60, 0), (4, 3)));
    assert_eq!(w46_px(&image.pixels, 64, 47, 1), [48, 48, 48, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 56, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 62, 1), [0, 220, 0, 255]);
    assert_eq!(w46_px(&image.pixels, 64, 63, 1), [255, 255, 255, 255]);
    assert!(fx.fire_round(due, 400), "the glyph round ends");
    let requests = fx.transport.requests();
    let main = requests.iter().find(|request| !content_images(request).is_empty()).expect("the glyph round sends an image");
    assert_eq!(content_images(main)[0], expected_url(&image.pixels, 64, 48, 90));
    let note = w46_image_note(main);
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=48 y=0 w=13 h=3 label={o_expected}")), "{note}");
    assert!(note.contains(&format!("kind=glyph_voice clickable=false bbox=x=60 y=0 w=4 h=3 label={w_expected}")), "{note}");
    assert!(!note.contains("to -0.150s"), "the evicted V(10.8) boundary must not survive: {note}");
    assert_eq!(note.matches("to now").count(), 1, "only W(10.9) stays ongoing: {note}");
}

/// A result that finishes after the Trigger configuration already moved to v2
/// but before `drain_config_events` can run is collected by the early
/// `collect_finished` path into a v1 prepared block. Draining the config event
/// must invalidate v1 ready blocks, and the upcoming v2 round must never
/// receive the old v1 image URL.
#[test]
fn early_collected_version_1_result_never_reaches_a_version_2_round() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    // Larger frames make the async raw encode long enough to catch a v1 block
    // in flight while the configuration is replaced.
    let mut fx = Fixture::with_scene(scene_with(1280, 720, 1.0), DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let planned = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    let handle = fx.register(0, planned.clone());
    let mut submitted = false;
    for _ in 0..1_000 {
        fx.step();
        if fx.host.preroll().submitted() > 0 {
            submitted = true;
            break;
        }
    }
    assert!(submitted, "a v1 block was handed to the encoder");
    let mut next = planned;
    next.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    fx.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(next),
            ConfigVersion::new(2).expect("a newer version"),
            fx.clock.now(),
        )
        .expect("the config replaces");
    // Emulate only the early collection part of `Host::step`: no step/drive, no
    // `drain_config_events` yet. The v1 result may legitimately finish into
    // `prepared`/ready here, because the old spec has not been drained yet.
    let now = fx.clock.now();
    let mut preroll = std::mem::take(fx.host.preroll_mut());
    let mut old_block = None;
    for _ in 0..20_000 {
        let _ = preroll.collect_finished(&fx.host, now);
        if let Some(block) = preroll
            .prepared()
            .iter()
            .find(|block| block.version == 1 && block.deadline_us == due)
            .cloned()
        {
            old_block = Some(block);
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    *fx.host.preroll_mut() = preroll;
    let old_block = old_block.expect("the in-flight v1 result is collected before config drain");
    assert_eq!(old_block.version, 1);
    assert_eq!(old_block.formats, vec!["raw".to_owned()]);
    let old_urls = block_urls(&old_block);
    assert!(!old_urls.is_empty());
    // Next normal step drains the config event (Invalidation::Version v2) and
    // invalidates v1 ready blocks before the v2 round is due.
    fx.step();
    assert!(
        fx.events(EventKind::TriggerConfigChanged)
            .iter()
            .any(|event| event.data["version"] == serde_json::json!(2)),
        "the config change was drained before the round"
    );
    fx.step_until(due + 10 * MS);
    assert!(fx.settle(300), "the v2 round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1, "one v2 model round");
    let images = content_images(&requests[0]);
    assert!(
        images.iter().all(|url| !old_urls.contains(url)),
        "the early-collected v1 image never reaches the v2 round: {images:?} vs {old_urls:?}"
    );
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

// ---------------------------------------------------------------------------
// Input block freshness: input.blocks[*].max_age_ms on delivered frame feeds
// ---------------------------------------------------------------------------

/// One 11 s periodic round with an image/video input block that names the
/// capture feed `feed:1`, optionally bounded by `max_age_ms`. The capture feed
/// window holds frames at due-250ms, due-150ms and due-50ms; at assembly now
/// is due, so the newest frame is 50 ms old. Returns the model requests, their
/// image URLs, their text parts and the round.aborted reasons.
fn input_max_age_round(max_age_ms: Option<u64>, with_text: bool) -> (usize, Vec<String>, Vec<String>, Vec<String>) {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::new(DevPlan::default());
    let feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    let mut config = model_trigger_cfg(due_ms, Some(1_000), vec![feed]);
    if !with_text {
        config.input.blocks.clear();
    }
    config.input.blocks.push(BlockSpec {
        kind: BlockKind::Image,
        source: Some("feed:1".to_owned()),
        max_age_ms,
        ..BlockSpec::default()
    });
    // The runtime under test is registered from the formal JSON configuration
    // path, not from a hand-set test-only setter: serialize the TriggerConfig,
    // parse the HostConfig document and resolve it like hr-host does.
    let document = json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"},
        "triggers": [serde_json::to_value(&config).expect("the trigger config is JSON")],
    });
    let host_config = hyperreactor_kernel::host::config::HostConfig::from_json_str(&document.to_string())
        .expect("the formal HostConfig document parses");
    let planned = host_config.resolve(fx.clock.now()).expect("the formal HostConfig resolves").triggers;
    assert_eq!(planned.len(), 1, "one resolved trigger");
    let resolved_max_age = planned[0]
        .config
        .input
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Image)
        .and_then(|block| block.max_age_ms);
    assert_eq!(resolved_max_age, max_age_ms, "max_age_ms survives parse and resolve");
    let _handle = fx.register(planned[0].slot, (*planned[0].config).clone());
    let block = fx.wait_block(due, 500).expect("the frame block is prepared before the deadline");
    assert_eq!(block.frames.len(), 3, "three captured instants are available");
    assert!(!block.images.is_empty(), "the encoder produced the image before assembly");
    assert!(fx.fire_round(due, 400), "the scheduled round settles");
    let requests = fx.transport.requests();
    let request = requests.last();
    let images = request.map(content_images).unwrap_or_default();
    let texts = request.map(content_texts).unwrap_or_default();
    let aborted = fx
        .events(EventKind::RoundAborted)
        .into_iter()
        .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
        .collect();
    (requests.len(), images, texts, aborted)
}

#[test]
fn input_block_max_age_ms_rejects_stale_delivered_frames_and_accepts_fresh_ones() {
    // Control 1: without a bound the 50 ms old frame reaches the request.
    let (requests, images, _, aborted) = input_max_age_round(None, true);
    assert_eq!(requests, 1, "the unbounded control sends one request");
    assert_eq!(images.len(), 1, "the unbounded control carries its frame");
    assert!(aborted.is_empty(), "the control is not aborted: {aborted:?}");
    // Control 2: the same holds when the image is the only input block.
    let (requests, images, _, aborted) = input_max_age_round(None, false);
    assert_eq!(requests, 1, "the image-only unbounded control sends one request");
    assert_eq!(images.len(), 1, "the image-only control carries its frame");
    assert!(aborted.is_empty(), "the image-only control is not aborted: {aborted:?}");

    // A bound looser than the 50 ms age accepts the delivered frame.
    let (requests, images, _, aborted) = input_max_age_round(Some(1_000), true);
    assert_eq!(requests, 1, "a fresh frame keeps the round observable");
    assert_eq!(images.len(), 1, "a frame within max_age_ms is sent");
    assert!(aborted.is_empty(), "the fresh bound does not abort: {aborted:?}");

    // A bound stricter than the 50 ms age turns the delivered frame into a
    // missing observation: it is not sent even though a prepared block existed.
    let (requests, images, texts, aborted) = input_max_age_round(Some(20), true);
    assert_eq!(requests, 1, "the text block still allows a request, without the stale image");
    assert!(images.is_empty(), "a frame older than max_age_ms must not be sent: {images:?}");
    assert!(
        texts.iter().any(|text| text.contains("no frame in the requested window")),
        "the missing observation is visible in the payload: {texts:?}"
    );
    assert!(aborted.is_empty(), "the text block keeps this round observable: {aborted:?}");

    // When the expired frame was the only possible observation, the round
    // fails closed with no model request at all.
    let (requests, images, _, aborted) = input_max_age_round(Some(20), false);
    assert_eq!(requests, 0, "no model request carries only an expired observation: {images:?}");
    assert!(images.is_empty());
    assert_eq!(aborted.len(), 1, "the image-only stale round aborts once: {aborted:?}");
    assert!(
        aborted[0].to_lowercase().contains("observation")
        || aborted[0].to_lowercase().contains("no frame"),
        "the abort names the missing observation: {aborted:?}"
    );
}

// ---------------------------------------------------------------------------
// Declared per-feed capture quality: formal config -> snapshot -> encode/ready/request
// ---------------------------------------------------------------------------

/// Resolve one TriggerConfig through the formal HostConfig JSON parser and
/// `resolve(now)` path, then return its planned slot and resolved config.
fn formal_resolved_trigger(fx: &Fixture, config: &TriggerConfig) -> (usize, TriggerConfig) {
    let document = json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"},
        "triggers": [serde_json::to_value(config).expect("the trigger config is JSON")],
    });
    let host_config = hyperreactor_kernel::host::config::HostConfig::from_json_str(&document.to_string())
        .expect("the formal HostConfig document parses");
    let planned = host_config.resolve(fx.clock.now()).expect("the formal HostConfig resolves").triggers;
    assert_eq!(planned.len(), 1, "one resolved trigger");
    (planned[0].slot, (*planned[0].config).clone())
}

#[test]
fn declared_quality_is_per_feed_in_the_ready_keys_and_final_jpeg_while_device_requests_stay_at_device_quality() {
    let due_ms = 11_000;
    let due = due_ms * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 77;
    });
    let mut feed_a = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    feed_a.quality = 20;
    let mut feed_b = feed_cfg(2, preroll_window(200, 10.0), &["raw"]);
    feed_b.quality = 95;
    let config = model_trigger_cfg(due_ms, Some(1_000), vec![feed_a, feed_b]);
    let (slot, resolved) = formal_resolved_trigger(&fx, &config);
    assert_eq!(
        resolved.capture.feeds.iter().map(|feed| feed.quality).collect::<Vec<_>>(),
        vec![20, 95],
        "declared per-feed qualities survive formal JSON parse and resolve"
    );
    let _handle = fx.register(slot, resolved);

    let mut prepared = None;
    for _ in 0..3000 {
        fx.step();
        let blocks: Vec<_> = fx
            .host
            .preroll()
            .prepared()
            .iter()
            .filter(|block| block.deadline_us == due)
            .cloned()
            .collect();
        if blocks.len() == 2 {
            prepared = Some(blocks);
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let blocks = prepared.expect("both feed blocks are prepared before the deadline");
    let block_a = blocks.iter().find(|block| block.feed_id == "1").expect("feed 1 block");
    let block_b = blocks.iter().find(|block| block.feed_id == "2").expect("feed 2 block");
    assert_eq!(block_a.quality, 20, "feed 1 carries its own declared quality");
    assert_eq!(block_b.quality, 95, "feed 2 carries its own declared quality");
    let expected_a = block_urls(block_a);
    let expected_b = block_urls(block_b);
    assert_eq!(expected_a, vec![expected_url(&block_a.images[0].pixels, 64, 48, 20)]);
    assert_eq!(expected_b, vec![expected_url(&block_b.images[0].pixels, 64, 48, 95)]);
    assert_ne!(expected_a[0], expected_url(&block_a.images[0].pixels, 64, 48, 77));
    assert_ne!(expected_a[0], expected_b[0], "two feeds do not share a quality payload");
    assert_eq!(fx.host.preroll().ready_stats().blocks, 2, "each feed has its own ready block");
    let captures = fx.dev.capture_requests();
    assert!(!captures.is_empty());
    assert!(
        captures.iter().all(|request| request.quality == 77),
        "device capture requests keep the host device.capture_quality, not the feed encoding quality"
    );

    assert!(fx.fire_round(due, 400), "the two-feed round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    let images = content_images(&requests[0]);
    assert_eq!(images.len(), 2, "both capture feeds reach the final request");
    assert_eq!(images[0], expected_a[0], "feed 1's JPEG uses its declared quality 20");
    assert_eq!(images[1], expected_b[0], "feed 2's JPEG uses its declared quality 95");
    let stats = fx.host.preroll().ready_stats();
    assert!(stats.hits >= 2, "both images hit ready blocks keyed by their own quality: {stats:?}");
    assert_eq!(fx.host.image_url_calls(), 0, "no post-trigger host encode was needed");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 1);
}

#[test]
fn changing_declared_quality_drops_old_ready_blocks_and_the_next_round_uses_the_new_quality() {
    let due1 = 11_000 * MS;
    let due2 = 16_000 * MS;
    let mut fx = Fixture::with_tune(DevPlan::default(), |config| {
        config.device.capture_quality = 77;
    });
    let mut feed = feed_cfg(1, preroll_window(200, 10.0), &["raw"]);
    feed.quality = 20;
    let mut config = model_trigger_cfg(11_000, Some(5_000), vec![feed]);
    config.limits.max_fires = Some(2);
    config.lifecycle.renew_mode = RenewMode::Auto;
    let (slot, resolved) = formal_resolved_trigger(&fx, &config);
    assert_eq!(resolved.capture.feeds[0].quality, 20);
    let handle = fx.register(slot, resolved);

    let block1 = fx.wait_block(due1, 500).expect("the version-1 block is prepared");
    assert_eq!((block1.version, block1.quality), (1, 20));
    assert!(fx.fire_round(due1, 400), "the first round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(content_images(&requests[0])[0], block_urls(&block1)[0]);
    let before = fx.host.preroll().ready_stats();
    assert!(before.blocks >= 1, "the old quality block remains cached until invalidation: {before:?}");

    // A drain-class quality edit on the live Trigger becomes version 2. Its
    // config event must invalidate the old version's ready blocks; otherwise
    // an old-quality URL could remain addressable past its declared policy.
    let now = fx.clock.now();
    let mut next: TriggerConfig = fx.host.kernel().config(handle).expect("the live config").as_ref().clone();
    next.capture.feeds[0].quality = 60;
    fx.host
        .kernel_mut()
        .replace_config(handle, Arc::new(next), ConfigVersion::new(2).expect("version 2"), now)
        .expect("the quality edit is accepted");
    fx.step();
    let after = fx.host.preroll().ready_stats();
    assert!(
        after.invalidated > before.invalidated && after.blocks == 0,
        "old version ready blocks are invalidated on the quality edit: before={before:?}, after={after:?}"
    );

    let mut block2 = None;
    for _ in 0..12000 {
        fx.step();
        if let Some(block) = fx
            .host
            .preroll()
            .prepared()
            .iter()
            .find(|block| block.deadline_us == due2 && block.version == 2 && block.quality == 60)
        {
            block2 = Some(block.clone());
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let block2 = block2.expect("the version-2 block is prepared for the next period");
    assert_eq!((block2.version, block2.quality), (2, 60));
    assert_eq!(block_urls(&block2), vec![expected_url(&block2.images[0].pixels, 64, 48, 60)]);
    assert_ne!(block_urls(&block2)[0], block_urls(&block1)[0]);
    assert!(fx.fire_round(due2, 400), "the second round ends");
    let requests = fx.transport.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(content_images(second)[0], block_urls(&block2)[0], "the new round uses quality 60");
    assert_ne!(content_images(second)[0], block_urls(&block1)[0], "not the old quality 20 payload");
    assert_eq!(fx.host.image_url_calls(), 0, "the new ready block is hit at quality 60");
    assert_eq!(fx.events(EventKind::RoundCommitted).len(), 2);
}
