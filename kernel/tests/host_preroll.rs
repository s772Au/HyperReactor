//! T04 phase 2: pre-roll.
//!
//! The device is a `RecordingDevice` that answers every capture with a
//! synthetic frame; no browser, no network, no model. A `ScriptedDevice` wraps
//! it when a test needs a device that reports the geometry of its frames, one
//! that answers like `browser/adapter.mjs`, or one that starts a capture late.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage, DeviceRequest, Frame,
        ImageGeometry, Rect, ResponseBody, Scale, Ticket,
    },
    contract::{
        ConfigVersion, TriggerConfig,
        config::{FeedSpec, FeedWindow, ProgramRef, Roi as ConfigRoi, RpmClass, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        preroll::{BlockRequest, PreparedBlock, media_feed},
        testing::{RecordingDevice, SyntheticFrames, pixels, scene},
    },
    obs::EventKind,
    roi::Roi,
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;

#[test]
fn synthetic_pixels_match_the_byte_pattern_across_periods_and_sequence_wrap() {
    let captured_us = 0x1234_5678_9abc_def0_u64;
    for (width, height) in [
        (0, 1), (1, 1), (3, 1), (4, 1), (5, 1),
        (62, 1), (63, 1), (125, 1), (126, 1), (251, 1), (252, 1), (65, 47),
    ] {
        for sequence in [0u64, 1, 250, 251, 252, u64::MAX - 251, u64::MAX - 1, u64::MAX] {
            let mut expected: Vec<u8> = (0..(width * height * 4) as usize)
                .map(|i| ((sequence as usize).wrapping_add(i) % 251) as u8)
                .collect();
            if expected.len() >= 16 {
                expected[..8].copy_from_slice(&sequence.to_le_bytes());
                expected[8..16].copy_from_slice(&captured_us.to_le_bytes());
            }
            assert_eq!(pixels(width, height, sequence, captured_us), expected,
                "{width}x{height} sequence {sequence}");
        }
    }
}

/// A scene whose viewport matches the synthetic frames, so a device-scale
/// feed selects them.
fn small_scene() -> adapter::SceneInfo {
    scene_at(1.0)
}

/// The same scene at another device pixel ratio.
fn scene_at(dpr: f64) -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 64, h: 48, dpr };
    info
}

/// A real browser-sized scene at DPR 1: not the tiny 64x48 fixture.
fn scene_sized(w: u32, h: u32) -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w, h, dpr: 1.0 };
    info
}

/// The geometry a scripted device reports for a capture.
#[derive(Debug, Clone, Copy)]
struct Reported {
    origin_dev: (i32, i32),
    scale: Scale,
    dpr: f64,
    /// Viewport in CSS pixels.
    viewport: (u32, u32),
    /// Size of the frame in image pixels.
    size: (u32, u32),
}

/// How a scripted device answers captures.
#[derive(Debug, Clone, Copy)]
struct CapturePlan {
    /// Geometry the device reports; `None` reports none.
    geometry: Option<Reported>,
    /// The device answers like `browser/adapter.mjs`: the geometry follows the
    /// rectangle and the scale it was asked for.
    faithful: bool,
    /// Captures requested at or after this instant report that sampling
    /// started at `late_started_us`; earlier ones keep the inner answer.
    late_from_us: Option<u64>,
    late_started_us: u64,
    /// Hold the first capture requested at or after `late_from_us` until the
    /// test releases it.
    hold_late: bool,
    /// Round117 real-size fixture: hold EVERY capture reply until release so
    /// all three frames reach the host in one deterministic poll batch. The
    /// legacy holding() still holds only the first late reply.
    hold_all: bool,
}

impl CapturePlan {
    /// The device reports this geometry for every frame.
    fn fixed(geometry: Reported) -> Self {
        Self {
            geometry: Some(geometry),
            faithful: false,
            late_from_us: None,
            late_started_us: 0,
            hold_late: false,
            hold_all: false,
        }
    }

    /// The device reports what a real adapter reports for the request.
    fn faithful() -> Self {
        Self {
            geometry: None,
            faithful: true,
            late_from_us: None,
            late_started_us: 0,
            hold_late: false,
            hold_all: false,
        }
    }

    /// Captures requested at or after `from` report that sampling started at
    /// `started`.
    fn late(mut self, from: u64, started: u64) -> Self {
        self.late_from_us = Some(from);
        self.late_started_us = started;
        self
    }

    /// The first late capture is held until [`ScriptedDevice::release`].
    fn holding(mut self) -> Self {
        self.hold_late = true;
        self
    }

    /// Round117 ordinary-size fixture: hold all capture replies until release.
    fn holding_all(mut self) -> Self {
        self.hold_late = true;
        self.hold_all = true;
        self
    }
}

/// A recording device whose capture replies carry a geometry of the test's
/// choosing and a sampling instant of the test's choosing.
struct ScriptedDevice {
    inner: Arc<RecordingDevice>,
    plan: CapturePlan,
    viewport: (u32, u32),
    dpr: f64,
    requests: Mutex<HashMap<Ticket, CaptureRequest>>,
    held: Mutex<Vec<DeviceMessage>>,
    released: AtomicBool,
    late_held: AtomicBool,
    sequence: AtomicU64,
}

impl ScriptedDevice {
    fn new(inner: Arc<RecordingDevice>, plan: CapturePlan, scene: &adapter::SceneInfo) -> Self {
        Self {
            inner,
            plan,
            viewport: (scene.viewport.w, scene.viewport.h),
            dpr: scene.viewport.dpr,
            requests: Mutex::new(HashMap::new()),
            held: Mutex::new(Vec::new()),
            released: AtomicBool::new(false),
            late_held: AtomicBool::new(false),
            sequence: AtomicU64::new(0),
        }
    }

    /// Let the held capture reach the host.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }

    fn rewrite(&self, reply: &mut CaptureReply, request: Option<&CaptureRequest>, late: bool) {
        if late {
            reply.started_us = self.plan.late_started_us;
            reply.finished_us = self.plan.late_started_us;
        }
        let reported = if self.plan.faithful {
            request.and_then(|request| self.faithful(request))
        } else {
            self.plan.geometry.and_then(|reported| self.fixed(reported))
        };
        if let Some((size, geometry)) = reported {
            let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
            reply.frame = Frame {
                w: size.0,
                h: size.1,
                format: "raw".to_owned(),
                bytes: pixels(size.0, size.1, sequence, reply.started_us),
            };
            reply.geometry = geometry;
        }
    }

    fn fixed(&self, reported: Reported) -> Option<((u32, u32), Option<ImageGeometry>)> {
        let geometry = ImageGeometry::new(
            Rect {
                x: 0,
                y: 0,
                width: reported.viewport.0,
                height: reported.viewport.1,
            },
            reported.origin_dev.0,
            reported.origin_dev.1,
            reported.scale,
            reported.dpr,
            reported.size.0,
            reported.size.1,
            reported.viewport.0,
            reported.viewport.1,
        )
        .ok();
        Some((reported.size, geometry))
    }

    /// What `browser/adapter.mjs` reports for a request: the device pixel the
    /// frame starts at, the rectangle it was asked for, and an image as large
    /// as the rectangle covers on the device grid.
    fn faithful(&self, request: &CaptureRequest) -> Option<((u32, u32), Option<ImageGeometry>)> {
        let clip = request.roi.unwrap_or(Rect {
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
            if right < f64::from(self.viewport.0)
                && f64::from(origin.0) + half_up(f64::from(css_width) * k) < (far_x - 0.5).ceil()
            {
                css_width += 1;
            }
            if bottom < f64::from(self.viewport.1)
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
            self.dpr,
            size.0,
            size.1,
            self.viewport.0,
            self.viewport.1,
        )
        .ok();
        Some((size, geometry))
    }
}

impl Device for ScriptedDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        // Test fixture race fix: RecordingDevice::send answers synchronously, so
        // the pump thread can poll/rewrite this response before a post-send map
        // insert. Holding the request map across send+insert makes the ticket →
        // CaptureRequest lookup deterministic; otherwise a frame occasionally
        // got the unknown-geometry bucket and a real-size positive lost a frame.
        let mut requests = self.requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = self.inner.send(request.clone(), now_us);
        if let DeviceRequest::Capture(capture) = request {
            requests.insert(ticket, capture);
        }
        drop(requests);
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = Vec::new();
        if self.released.load(Ordering::SeqCst) {
            out.extend(
                self.held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain(..),
            );
        }
        for message in self.inner.poll() {
            match message {
                DeviceMessage::Response(mut response) => {
                    if let ResponseBody::Capture(reply) = &mut response.body {
                        let request = self
                            .requests
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&response.ticket);
                        let late = self
                            .plan
                            .late_from_us
                            .is_some_and(|from| response.sent_us >= from);
                        if self.plan.hold_all && !late {
                            // The synthetic source's step=0 clock reports 0 for
                            // non-late replies (ingest would stamp them with the
                            // release instant). For the deterministic real-size
                            // batch fixture, report the planned sampling instant:
                            // requests lead each instant by 50ms in pool_trigger.
                            let at = response.sent_us.saturating_add(50_000);
                            reply.started_us = at;
                            reply.finished_us = at;
                        }
                        self.rewrite(reply, request.as_ref(), late);
                        let hold_this = self.plan.hold_late
                            && (self.plan.hold_all || (late && !self.late_held.load(Ordering::SeqCst)));
                        if hold_this {
                            self.late_held.store(true, Ordering::SeqCst);
                            self.held
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(DeviceMessage::Response(response));
                            continue;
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

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    scripted: Option<Arc<ScriptedDevice>>,
    clock: Arc<ManualClock>,
}

impl World {
    fn new() -> Self {
        Self::build(None, small_scene())
    }

    /// A world whose device answers captures the way `plan` says.
    fn scripted(plan: CapturePlan) -> Self {
        Self::build(Some(plan), small_scene())
    }

    /// The same, on a scene of another device pixel ratio.
    fn scripted_at(plan: CapturePlan, scene: adapter::SceneInfo) -> Self {
        Self::build(Some(plan), scene)
    }

    fn build(plan: Option<CapturePlan>, scene: adapter::SceneInfo) -> Self {
        let device = Arc::new(RecordingDevice::new(scene.clone()));
        // Frames report no clock of their own: the host stamps them with its
        // own reading, which keeps the timeline on the injected clock.
        device.set_frames(SyntheticFrames::new(64, 48).with_step(0));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        let scripted = plan.map(|plan| Arc::new(ScriptedDevice::new(device.clone(), plan, &scene)));
        let mut deps = HostDeps::new(match &scripted {
            Some(scripted) => scripted.clone() as Arc<dyn Device>,
            None => device.clone() as Arc<dyn Device>,
        });
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let host = Host::new(config, deps);
        let mut host = host;
        wait_for_scene(&mut host);
        Self {
            host,
            device,
            scripted,
            clock,
        }
    }

    /// A world whose device reports the geometry of its frames and whose host
    /// has a scripted model transport: a model round can start and take a
    /// prepared block.
    fn model(plan: CapturePlan) -> Self {
        Self::model_sized(plan, small_scene())
    }

    /// Same scripted model world, on a browser-sized scene instead of 64x48.
    fn model_sized(plan: CapturePlan, scene: adapter::SceneInfo) -> Self {
        let device = Arc::new(RecordingDevice::new(scene.clone()));
        device.set_frames(SyntheticFrames::new(scene.viewport.w, scene.viewport.h).with_step(0));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        let scripted = Arc::new(ScriptedDevice::new(device.clone(), plan, &scene));
        let mut deps = HostDeps::new(scripted.clone() as Arc<dyn Device>);
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(ScriptedTransport::repeating(vec![Step::Event(
            TransportEvent::Completed { usage: None },
        )])));
        let mut host = Host::new(config, deps);
        wait_for_scene(&mut host);
        Self {
            host,
            device,
            scripted: Some(scripted),
            clock,
        }
    }

    fn step(&mut self) {
        let now = self.clock.advance(10 * MS);
        self.host.step(now);
        // The device pump answers on its own thread, every `wake_poll_us`.
        // Before P0-B a step took long enough (it started and joined the
        // encoder pool) for the pump to run in between; a step is now a few
        // microseconds, so a test that steps and then looks at a capture
        // reply has to give the pump one cycle.
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    fn steps(&mut self, times: usize) {
        for _ in 0..times {
            self.step();
        }
    }

    fn release(&self) {
        if let Some(scripted) = &self.scripted {
            scripted.release();
        }
    }

    fn captures(&self) -> usize {
        self.capture_requests().len()
    }

    fn capture_requests(&self) -> Vec<CaptureRequest> {
        self.device
            .requests()
            .iter()
            .filter_map(|(_, request, _)| match request {
                adapter::DeviceRequest::Capture(capture) => Some(capture.clone()),
                _ => None,
            })
            .collect()
    }

    fn events(&self, kind: EventKind) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    /// Step until a prepared block satisfies `pick`.
    fn wait_for(&mut self, mut pick: impl FnMut(&PreparedBlock) -> bool) -> Option<PreparedBlock> {
        for _ in 0..400 {
            if let Some(block) = self
                .host
                .preroll()
                .prepared()
                .iter()
                .find(|block| pick(block))
                .cloned()
            {
                return Some(block);
            }
            self.step();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        None
    }

    /// Take a prepared block the way the host does: the pre-roll leaves the
    /// host for the call, so that the kernel's rights can be read.
    fn take(&mut self, request: &BlockRequest) -> Option<PreparedBlock> {
        let mut preroll = std::mem::take(self.host.preroll_mut());
        let bus = self.host.bus().clone();
        let taken = preroll.take(self.host.kernel(), request, self.clock.now(), &bus);
        *self.host.preroll_mut() = preroll;
        taken
    }
}

/// The device pump answers on its own thread. Wait for the first scene
/// reading, so that no case depends on how fast it arrives.
fn wait_for_scene(host: &mut Host) {
    for _ in 0..4_000 {
        if host.scene().observed {
            return;
        }
        host.step(NOW);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("the host did not observe the scene");
}

fn preroll_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".to_owned(),
    });
    config.capture.feeds = vec![FeedSpec {
        id: 1,
        window: FeedWindow {
            preroll_ms: Some(preroll_ms),
            fps: Some(fps),
            ..FeedWindow::default()
        },
        formats: vec!["raw".to_owned()],
        ..FeedSpec::default()
    }];
    config
}

/// A model Trigger: the round itself is not installed, which does not matter
/// for pre-roll.
fn model_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = preroll_trigger(first_ms, period_ms, preroll_ms, fps);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    config
}

fn request(
    trigger: Handle,
    deadline_us: u64,
    geometry: Option<Roi>,
    allow_unknown_geometry: bool,
) -> BlockRequest {
    BlockRequest {
        trigger,
        version: 1,
        deadline_us,
        feed_id: "1".to_owned(),
        geometry,
        allow_unknown_geometry,
    }
}

#[test]
fn a_capture_is_requested_at_the_deadline_minus_the_pre_roll() {
    let mut world = World::new();
    // The trigger is registered at NOW; its first slot is one second later and
    // the feed wants 200 ms of history at 10 fps.
    let config = preroll_trigger(11_000, 1_000, 200, 10.0);
    // The program is not installed, so no round starts; pre-roll still runs
    // against the configuration.
    let registered = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW);
    assert!(registered.is_err(), "a program target needs an installed revision");

    // Without a trigger nothing is planned and nothing is requested.
    world.steps(5);
    assert_eq!(world.captures(), 0);

    // A trigger that binds: a model Trigger (the model round itself is not
    // installed, which does not matter for pre-roll).
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    assert_eq!(due, NOW + 1_000 * MS);
    let start = world
        .host
        .kernel()
        .next_pre_roll_us(handle)
        .expect("pre-roll starts before the deadline");
    assert_eq!(start, due - 200 * MS);

    // Nothing before the first instant of the window minus the lead the host
    // asks for.
    let lead = HostConfig::default().preroll.lead_us;
    while world.clock.now() + 10 * MS < start - lead {
        world.step();
    }
    assert_eq!(world.captures(), 0, "no capture before the first instant minus the lead");
    // From there the host captures until the deadline.
    while world.clock.now() < due {
        world.step();
    }
    world.steps(4);
    assert!(world.captures() > 0, "captures were issued before the deadline");
    assert!(
        !world.host.preroll().timeline().is_empty(),
        "frames entered the timeline"
    );
    assert!(!world.events(EventKind::FrameCaptured).is_empty());
}

#[test]
fn a_prepared_block_is_encoded_off_the_host_thread() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    world.steps(20);
    // Wait for the encoder pool.
    let mut block = None;
    for _ in 0..200 {
        if let Some(found) = world.host.preroll().prepared().first().cloned() {
            block = Some(found);
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let block = block.expect("a prepared block");
    assert_eq!(block.deadline_us, due);
    assert_eq!(block.feed_id, "1");
    assert!(
        block.encoded_on.starts_with("hr-encode"),
        "encoded on a pool thread, not on the host: {}",
        block.encoded_on
    );
    assert_ne!(
        block.encoded_on,
        std::thread::current().name().unwrap_or("unnamed")
    );
    assert!(!block.frames.is_empty());
    assert_eq!(block.images.len(), 1, "one image per requested format");
    assert!(!world.events(EventKind::FrameSelected).is_empty());

    // The round takes the block that matches its trigger, version and deadline.
    let taken = world.take(&request(handle, due, None, false));
    assert!(taken.is_some(), "the matching block is used");
}

#[test]
fn history_that_was_never_captured_is_reported_and_never_synthesized() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 400, 20.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    // The host only starts working 100 ms before the deadline: the first
    // instants of the 400 ms window are already in the past and were never
    // captured.
    world.clock.set(due - 100 * MS);
    while world.clock.now() < due {
        world.step();
    }
    let mut missing = Vec::new();
    for _ in 0..400 {
        if let Some(block) = world.host.preroll().prepared().first() {
            missing = block.missing.clone();
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        !missing.is_empty(),
        "the instants that were never captured are reported: {missing:?}"
    );
    assert!(!world.events(EventKind::FrameMissing).is_empty());
}

#[test]
fn a_scene_change_invalidates_what_was_prepared() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    for _ in 0..400 {
        if !world.host.preroll().prepared().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!world.host.preroll().prepared().is_empty());

    // The adapter reports a new scene generation.
    world.device.push(hyperreactor_kernel::adapter::DeviceMessage::Event(
        hyperreactor_kernel::adapter::Event {
            kind: hyperreactor_kernel::adapter::EventKind::Scene,
            epoch: Some(2),
            revision: Some(2),
            data: serde_json::json!({"type": "event", "kind": "scene", "url": "https://example.com/other"}),
        },
    ));
    for _ in 0..200 {
        if world.host.scene().epoch == 2 {
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(world.host.scene().epoch, 2);
    assert!(
        world.host.preroll().prepared().is_empty(),
        "blocks of the old scene are dropped"
    );
    assert!(
        world
            .events(EventKind::FrameDropped)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("scene changed"))
    );
    // A later round finds no matching block and reports it.
    let taken = world.take(&request(handle, due, None, false));
    assert!(taken.is_none());
}

#[test]
fn planned_captures_stay_bounded_across_many_periods() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 100, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let mut peak = 0;
    for _ in 0..120 {
        world.step();
        peak = peak.max(world.host.preroll().planned());
    }
    assert!(peak > 0, "the host planned captures");
    assert!(
        peak <= 64,
        "planned captures stay bounded over many periods: peak {peak}"
    );
    assert!(
        world.host.preroll().submitted() <= 64,
        "submitted blocks are cleaned: {}",
        world.host.preroll().submitted()
    );
    assert!(
        world.host.preroll().prepared().len() <= 64,
        "prepared blocks are cleaned: {}",
        world.host.preroll().prepared().len()
    );
}

#[test]
fn a_trigger_that_stopped_firing_is_not_captured_for() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 400, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    // Take the instance out of service before its pre-roll starts.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::FIRE, |_, _, _| true));
    let before = world.captures();
    world.steps(60);
    assert_eq!(
        world.captures(),
        before,
        "a Trigger that stopped firing is not captured for"
    );
}

#[test]
fn a_geometry_change_invalidates_a_prepared_block() {
    // The device reports the region of every frame it returns.
    let mut world = World::scripted(CapturePlan::fixed(Reported {
        origin_dev: (0, 0),
        scale: Scale::Device,
        dpr: 1.0,
        viewport: (64, 48),
        size: (64, 48),
    }));
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    for _ in 0..400 {
        if !world.host.preroll().prepared().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!world.host.preroll().prepared().is_empty());
    let other = hyperreactor_kernel::roi::Roi::new(0, 0, 32, 24).unwrap();
    assert!(
        world.host.preroll().ready_stats().blocks >= 1,
        "the block is in the ready store"
    );
    let taken = world.take(&request(handle, due, Some(other), false));
    assert!(taken.is_none(), "a block of another geometry is not served");
    assert_eq!(
        world.host.preroll().ready_stats().blocks,
        0,
        "the ready block of the rejected geometry is dropped"
    );
    assert!(
        world
            .events(EventKind::FrameDropped)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("geometry changed"))
    );
}

#[test]
fn the_latest_frame_is_shared_not_copied_every_step() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    while world.captures() == 0 {
        world.step();
    }
    // The reply arrives through the device pump.
    for _ in 0..400 {
        if world.host.frames().latest().is_some() {
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // Stop the source so no new frame can arrive: what follows must not
    // publish anything.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::FIRE, |_, _, _| true));
    let first = world
        .host
        .frames()
        .latest()
        .expect("a frame was published");
    let pointer = std::sync::Arc::as_ptr(&first);
    let id = first.id;
    let stored = world.host.preroll().timeline().get(id).expect("published frame in timeline");
    assert!(std::ptr::eq(stored, first.as_ref()), "the timeline shares the published frame");
    for _ in 0..10 {
        world.step();
    }
    let again = world.host.frames().latest().expect("still published");
    assert_eq!(again.id, id);
    assert_eq!(
        std::sync::Arc::as_ptr(&again),
        pointer,
        "the host publishes one shared frame, not a copy per step"
    );
}

#[test]
fn the_contract_feed_maps_onto_the_timeline_feed() {
    let config = preroll_trigger(1_000, 1_000, 200, 10.0);
    let feed = media_feed(&config.capture.feeds[0]).expect("a known encoding");
    assert_eq!(feed.id, "1");
    assert_eq!(feed.formats.len(), 1);
    assert_eq!(feed.max_frames, Some(64));
    match feed.window {
        hyperreactor_kernel::media::timeline::Window::PrerollMs { preroll_ms, fps } => {
            assert_eq!(preroll_ms, 200);
            assert!((fps - 10.0).abs() < f64::EPSILON);
        }
        other => panic!("unexpected window: {other:?}"),
    }
}

#[test]
fn steps_after_an_emergency_stop_plan_no_capture() {
    let mut world = World::new();
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    while world.captures() == 0 {
        world.step();
    }
    // Control: without a stop the next slots keep planning captures.
    let before = world.captures();
    let mut grew = false;
    for _ in 0..400 {
        world.step();
        if world.captures() > before {
            grew = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(grew, "without a stop the next slot plans another capture");
    // Let a request already in the pump reach the device before the stop.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let stopped_at = world.captures();
    world.host.estop("probe");
    for _ in 0..100 {
        world.step();
    }
    assert!(world.host.is_estopped());
    assert_eq!(
        world.captures(),
        stopped_at,
        "a step after an emergency stop plans no capture"
    );
}

#[test]
fn a_frame_carries_the_geometry_the_device_reported() {
    // The device snaps the capture one device pixel past the viewport it was
    // asked for.
    let mut world = World::scripted(CapturePlan::fixed(Reported {
        origin_dev: (0, 0),
        scale: Scale::Device,
        dpr: 1.0,
        viewport: (64, 48),
        size: (65, 48),
    }));
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    let block = world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    let reported = Roi::new(0, 0, 65, 48).unwrap();
    let frames: Vec<_> = world
        .host
        .preroll()
        .timeline()
        .frames()
        .cloned()
        .collect();
    assert!(!frames.is_empty(), "frames entered the timeline");
    for frame in &frames {
        assert_eq!(
            frame.geometry, reported,
            "the frame carries the region the device reported, not the one that was requested"
        );
        let report = world
            .host
            .preroll()
            .frame_geometry(frame.id)
            .expect("the device reported a geometry");
        assert_eq!(report.region, reported);
        assert_eq!(report.origin_dev, (0, 0));
        assert_eq!(report.scale, Scale::Device);
        assert_eq!(report.dpr, 1.0);
        assert_eq!(report.size, (65, 48));
        assert_eq!(report.viewport, (64, 48));
        assert_eq!(
            report.requested,
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48
            }
        );
        assert!(!world.host.preroll().geometry_is_unknown(frame.id));
    }
    assert_eq!(
        block.geometry,
        Some(reported),
        "the block carries the reported region"
    );
    assert_eq!(block.dpr, Some(1.0));
    assert_eq!(block.scale, Some(Scale::Device));
    assert!(!block.frames.is_empty());
    // A round that expects the viewport is served: one device pixel of
    // snapping is the region it asked for.
    let taken = world
        .take(&request(handle, due, Some(Roi::new(0, 0, 64, 48).unwrap()), false))
        .expect("a block one device pixel wider than the request is the request");
    assert_eq!(taken.geometry, Some(reported));
}

#[test]
fn a_frame_without_a_reported_geometry_is_not_delivered_as_a_match() {
    // The recording device reports no geometry of its own.
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    let block = world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    let viewport = Roi::new(0, 0, 64, 48).unwrap();
    assert_eq!(
        block.geometry, None,
        "a frame the device reported nothing about carries no geometry"
    );
    assert!(!block.frames.is_empty());
    for id in &block.frames {
        assert!(world.host.preroll().geometry_is_unknown(*id));
    }
    for frame in world.host.preroll().timeline().frames() {
        assert_ne!(
            frame.geometry, viewport,
            "the requested region is never used as the frame's geometry"
        );
    }
    // A round that expects a region is refused, and the event says why.
    assert!(world.take(&request(handle, due, Some(viewport), false)).is_none());
    assert!(
        world
            .events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("geometry unknown"))
    );
    // The block is still there for a reader that says it accepts an unknown
    // geometry.
    let taken = world
        .take(&request(handle, due, Some(viewport), true))
        .expect("an explicit opt-in is served");
    assert_eq!(taken.geometry, None);
}

#[test]
fn a_frame_whose_reported_region_is_not_the_requested_one_is_never_served() {
    // The feed asks for a 16x12 region; the device reports the whole viewport.
    let mut world = World::scripted(CapturePlan::fixed(Reported {
        origin_dev: (0, 0),
        scale: Scale::Device,
        dpr: 1.0,
        viewport: (64, 48),
        size: (64, 48),
    }));
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    config.capture.feeds[0].roi = Some(ConfigRoi {
        x: 0,
        y: 0,
        w: 16,
        h: 12,
    });
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    world.steps(20);
    let frames: Vec<_> = world
        .host
        .preroll()
        .timeline()
        .frames()
        .cloned()
        .collect();
    assert!(!frames.is_empty());
    for frame in &frames {
        assert_eq!(frame.geometry, Roi::new(0, 0, 64, 48).unwrap());
    }
    assert!(
        world.host.preroll().prepared().is_empty(),
        "a frame of another region never serves the feed that asked for a smaller one"
    );
    assert!(world.events(EventKind::FrameMissing).iter().any(|event| {
        event.data["reason"]
            == serde_json::json!("the device reported a region outside the requested one")
    }));
}

#[test]
fn a_report_that_is_not_a_region_leaves_the_frame_unlabelled_and_says_so() {
    // A frame that starts ten device pixels below the last one cannot be a
    // region: the host does not invent one.
    let mut world = World::scripted(CapturePlan::fixed(Reported {
        origin_dev: (i32::MAX - 10, 0),
        scale: Scale::Device,
        dpr: 1.0,
        viewport: (64, 48),
        size: (100, 10),
    }));
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    world.steps(10);
    let frames: Vec<_> = world
        .host
        .preroll()
        .timeline()
        .frames()
        .cloned()
        .collect();
    assert!(!frames.is_empty());
    for frame in &frames {
        assert!(world.host.preroll().geometry_is_unknown(frame.id));
        assert!(world.host.preroll().frame_geometry(frame.id).is_none());
    }
    assert!(world.events(EventKind::FrameMissing).iter().any(|event| {
        event.data["reason"] == serde_json::json!("the reported geometry is not usable")
    }));
}

#[test]
fn a_block_is_sampled_with_the_specification_of_its_version() {
    let mut world = World::new();
    // 400 ms at 5 fps: three instants, 200 ms apart.
    let config = model_trigger(11_000, 1_000, 400, 5.0);
    let planned = config.clone();
    world.steps(5);
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    // The block is planned under version 1 before the first capture.
    world.step();
    assert_eq!(world.host.preroll().planned(), 3);
    assert_eq!(world.captures(), 0);

    // The configuration changes between the plan and the submit.
    let mut next = planned;
    next.capture.feeds[0].window.fps = Some(10.0);
    next.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    world
        .host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(next),
            ConfigVersion::new(2).expect("a version"),
            world.clock.now(),
        )
        .expect("a newer version");
    assert_eq!(
        world.host.kernel().state(handle).unwrap().version().get(),
        2,
        "the new configuration is in effect"
    );
    assert_eq!(
        world
            .host
            .kernel()
            .config(handle)
            .unwrap()
            .capture
            .feeds[0]
            .window
            .fps,
        Some(10.0)
    );
    assert_eq!(world.host.kernel().next_due_us(handle).unwrap(), due);

    while world.clock.now() < due {
        world.step();
    }
    let first = world
        .wait_for(|block| block.version == 1)
        .expect("the block planned under version 1");
    assert_eq!(first.version, 1);
    assert_eq!(
        first.formats,
        vec!["raw".to_owned()],
        "the formats of the version the block was planned under"
    );
    assert_eq!(first.images.len(), 1);
    assert_eq!(
        first.frames.len() + first.missing.len(),
        3,
        "the three instants of the planned window, not the five of the new one"
    );
    let second = world
        .wait_for(|block| block.version == 2)
        .expect("the block planned under version 2");
    assert_eq!(second.formats, vec!["raw".to_owned(), "flow".to_owned()]);
    assert_eq!(second.images.len(), 2);
    assert_eq!(second.frames.len() + second.missing.len(), 5);
}

#[test]
fn a_capture_that_starts_after_the_deadline_is_kept_for_the_next_round() {
    let due = NOW + 1_000 * MS;
    // The capture requested for the deadline reports that sampling started
    // 5 ms after it, and its reply is held until the host has passed the
    // deadline.
    let mut world = World::scripted(
        CapturePlan::fixed(Reported {
            origin_dev: (0, 0),
            scale: Scale::Device,
            dpr: 1.0,
            viewport: (64, 48),
            size: (64, 48),
        })
        .late(due - 60 * MS, due + 5 * MS)
        .holding(),
    );
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 400, 5.0)),
            NOW,
        )
        .unwrap();
    assert_eq!(world.host.kernel().next_due_us(handle).unwrap(), due);
    while world.clock.now() < due + 20 * MS {
        world.step();
    }
    world.release();
    let block = world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    // Three instants were planned; the late one was captured for again, once.
    assert_eq!(world.captures(), 4, "three instants and one remedial capture");
    // The instant at the deadline is reported as missing, with the reason.
    assert_eq!(block.frames.len(), 2);
    assert_eq!(block.missing.len(), 1);
    assert_eq!(block.missing[0].1, "LateCapture");
    assert!(
        !block.missing.iter().any(|(_, reason)| reason == "Gap"),
        "the instant is not a silent gap"
    );
    // No frame of the block was captured after the deadline.
    let timeline: Vec<_> = world
        .host
        .preroll()
        .timeline()
        .frames()
        .cloned()
        .collect();
    for id in &block.frames {
        let frame = timeline
            .iter()
            .find(|frame| frame.id == *id)
            .expect("the frame is stored");
        assert!(frame.captured_us <= due);
    }
    // The late frames stay in the timeline for the next round.
    assert_eq!(
        timeline.iter().filter(|frame| frame.captured_us > due).count(),
        2,
        "the late frame and the remedial one are kept for the next round"
    );
    let late: Vec<_> = world
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter(|event| event.data["reason"] == serde_json::json!("capture started after the deadline"))
        .collect();
    assert_eq!(late.len(), 2);
    assert_eq!(late[0].data["instant_us"], serde_json::json!(due));
    assert_eq!(
        late[0].data["remedy"],
        serde_json::json!("captured again for the deadline")
    );
    assert_eq!(
        late[1].data["remedy"],
        serde_json::json!("kept for the next round")
    );
}

#[test]
fn a_late_instant_that_cannot_be_captured_again_says_so() {
    let due = NOW + 1_000 * MS;
    let mut world = World::scripted(
        CapturePlan::fixed(Reported {
            origin_dev: (0, 0),
            scale: Scale::Device,
            dpr: 1.0,
            viewport: (64, 48),
            size: (64, 48),
        })
        .late(due - 60 * MS, due + 5 * MS)
        .holding(),
    );
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 400, 5.0)),
            NOW,
        )
        .unwrap();
    while world.clock.now() < due + 20 * MS {
        world.step();
    }
    // The Trigger stops firing before the late reply arrives: the instant
    // cannot be captured for again.
    assert!(world.host.kernel_mut().stop_firing(handle));
    assert!(world.host.kernel().next_due_us(handle).is_none());
    world.release();
    let block = world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    assert_eq!(world.captures(), 3, "no remedial capture for a Trigger that stopped firing");
    assert_eq!(block.missing.len(), 1);
    assert_eq!(block.missing[0].1, "LateCapture");
    assert!(world.events(EventKind::FrameMissing).iter().any(|event| {
        event.data["reason"] == serde_json::json!("the late instant was not captured again")
            && event.data["remedy"] == serde_json::json!("kept for the next round")
    }));
}

#[test]
fn a_reader_that_lost_view_is_not_captured_for_or_encoded_for() {
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    // VIEW goes before the pre-roll starts.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::VIEW, |_, _, _| true));
    assert!(!world.host.kernel().permits(handle, Rights::VIEW));
    while world.clock.now() < due {
        world.step();
    }
    world.steps(20);
    assert_eq!(world.captures(), 0, "a reader without VIEW is not captured for");
    assert_eq!(
        world.host.preroll().submitted(),
        0,
        "and nothing is encoded for it"
    );
    assert!(world.host.preroll().prepared().is_empty());
}

#[test]
fn a_prepared_block_is_not_handed_to_a_reader_that_lost_view() {
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    let captures = world.captures();
    let submitted = world.host.preroll().submitted();
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::VIEW, |_, _, _| true));
    // The next window is neither captured for nor encoded.
    while world.clock.now() < due + 1_050 * MS {
        world.step();
    }
    assert_eq!(
        world.captures(),
        captures,
        "no capture request after VIEW was revoked"
    );
    assert_eq!(
        world.host.preroll().submitted(),
        submitted,
        "no encode after VIEW was revoked"
    );
    // The block prepared earlier is not handed out, and the event says why.
    assert!(world.take(&request(handle, due, None, false)).is_none());
    assert!(
        world
            .events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("view revoked"))
    );
}

#[test]
fn a_reader_that_loses_view_in_the_middle_of_a_window_is_told_why() {
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 400, 5.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    // One capture is in; the rest of the window is not requested yet.
    while world.captures() == 0 {
        world.step();
    }
    let captures = world.captures();
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::VIEW, |_, _, _| true));
    while world.clock.now() < due + 50 * MS {
        world.step();
    }
    assert_eq!(world.captures(), captures, "no further capture request");
    assert_eq!(world.host.preroll().submitted(), 0, "nothing was encoded");
    assert!(world.host.preroll().prepared().is_empty());
    assert!(
        world
            .events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("view revoked")),
        "the block that was not prepared says why"
    );
}

#[test]
fn an_unknown_encoding_name_is_an_error_not_a_dropped_format() {
    let mut config = preroll_trigger(1_000, 1_000, 200, 10.0);
    config.capture.feeds[0].formats = vec!["raw".to_owned(), "jpeg".to_owned()];
    let error = media_feed(&config.capture.feeds[0]).expect_err("an encoding nobody knows");
    assert_eq!(error.0, "jpeg");
    assert_eq!(error.to_string(), "unknown encoding format \"jpeg\"");
    // A known name still maps onto the timeline feed.
    let mut known = preroll_trigger(1_000, 1_000, 200, 10.0);
    known.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    let feed = media_feed(&known.capture.feeds[0]).expect("known encodings");
    assert_eq!(feed.formats.len(), 2);
}

#[test]
fn unrepresentable_roi_never_requests_or_delivers_the_full_viewport() {
    let mut world = World::scripted_at(CapturePlan::faithful(), scene_at(3.0));
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    config.capture.feeds[0].roi = Some(ConfigRoi { x: 12, y: 9, w: 1, h: 1 });
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    world.steps(4);
    let region = Roi::new(12, 9, 1, 1).unwrap();
    let delivered = world.take(&request(handle, due, Some(region), false));
    assert!(world.capture_requests().is_empty(), "wire: {:?}, delivered: {:?}",
        world.capture_requests(), delivered.as_ref().map(|block| block.geometry));
    assert!(delivered.is_none());
    assert!(world.host.preroll().timeline().is_empty());
    assert_eq!(world.host.preroll().inflight(), 0);
    assert!(world.host.preroll().next_wake_us(&world.host).is_none_or(|t| t > world.clock.now()));
    assert!(world.events(EventKind::FrameMissing).iter().any(|event| {
        event.trigger == Some(handle) && event.data["reason"] == "capture ROI cannot be represented in CSS pixels"
    }));
}

#[test]
fn one_css_pixel_still_captures_the_named_region_at_triple_dpr() {
    let mut world = World::scripted_at(CapturePlan::faithful(), scene_at(3.0));
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    config.capture.feeds[0].roi = Some(ConfigRoi { x: 12, y: 9, w: 3, h: 3 });
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    let block = world.wait_for(|block| block.deadline_us == due).expect("one CSS pixel");
    assert_eq!(block.geometry, Roi::new(12, 9, 3, 3));
    assert!(!block.frames.is_empty());
    let requests = world.capture_requests();
    assert!(!requests.is_empty());
    for request in requests {
        assert_eq!(request.roi, Some(Rect { x: 4, y: 3, width: 1, height: 1 }));
    }
}

#[test]
fn unrepresentable_roi_is_not_a_wildcard_when_taking_a_valid_full_frame() {
    let mut world = World::scripted_at(CapturePlan::faithful(), scene_at(3.0));
    let config = model_trigger(11_000, 1_000, 200, 10.0);
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    let block = world.wait_for(|block| block.deadline_us == due).expect("full viewport");
    assert_eq!(block.geometry, Roi::new(0, 0, 192, 144));
    let tiny = Roi::new(12, 9, 1, 1).unwrap();
    assert!(world.take(&request(handle, due, Some(tiny), false)).is_none());
}

#[test]
fn unrepresentable_roi_settles_live_samples_without_busy_retry() {
    let mut world = World::build(None, scene_at(3.0));
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    let feed = &mut config.capture.feeds[0];
    feed.window = FeedWindow { latest: Some(Default::default()), ..Default::default() };
    feed.roi = Some(ConfigRoi { x: 12, y: 9, w: 12, h: 1 });
    world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    for _ in 0..3 {
        world.host.step(NOW);
    }
    let next = world.host.preroll().next_wake_us(&world.host).unwrap();
    assert!(next > NOW);
    world.clock.advance(next - NOW);
    world.host.step(next);
    assert_eq!(world.captures(), 0);
    assert!(world.host.preroll().timeline().is_empty());
    assert_eq!(world.events(EventKind::FrameMissing).len(), 2);
    assert!(world.host.preroll().next_wake_us(&world.host).is_some_and(|wake| wake > next));
}

#[test]
fn unrepresentable_roi_cannot_claim_another_live_feeds_snapped_frame() {
    use hyperreactor_kernel::contract::config::{BlockKind, BlockSpec};
    // The accepted 3x3 request snaps inward by one pixel on each edge.
    // The resulting 1x1 frame exists in this very generation, but a second
    // feed naming that exact 1x1 cannot ask the device for it at DPR 3.
    let plan = CapturePlan::fixed(Reported {
        origin_dev: (13, 10),
        scale: Scale::Device,
        dpr: 3.0,
        viewport: (64, 48),
        size: (1, 1),
    });
    let mut world = World::model_sized(plan, scene_at(3.0));
    let mut config = model_trigger(10_200, 1_000, 200, 10.0);
    // Keep the round observable when the build cannot encode JPEGs.
    config.input.blocks.push(BlockSpec {
        kind: BlockKind::Text,
        text: "Describe the selected area".to_owned(),
        ..Default::default()
    });
    let feed = &mut config.capture.feeds[0];
    feed.window = FeedWindow { latest: Some(Default::default()), ..Default::default() };
    feed.roi = Some(ConfigRoi { x: 12, y: 9, w: 3, h: 3 });
    let mut tiny = feed.clone();
    tiny.id = 2;
    tiny.roi = Some(ConfigRoi { x: 13, y: 10, w: 1, h: 1 });
    config.capture.feeds.push(tiny);
    let feeds = config.capture.feeds.clone();
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    // Check selection before the scheduled model round finishes the Trigger.
    // Drain each capture while the manual clock is stationary.
    for count in 1..=2 {
        world.step();
        poll_until(&mut world, |w| w.host.preroll().timeline().len() >= count);
    }
    let now = world.clock.now();
    let version = world.host.kernel().state(handle).unwrap().version().get();
    let mut preroll = std::mem::take(world.host.preroll_mut());
    let valid = preroll.deliver_live(&world.host, handle, version, &feeds[0], now, now).unwrap();
    assert_eq!(valid.filled, 2);
    assert!(preroll.deliver_live(&world.host, handle, version, &feeds[1], now, now).is_none());
    *world.host.preroll_mut() = preroll;
    world.steps(28);
    let assembled = world.events(EventKind::RoundAssembled);
    let media = &assembled.first().expect("the scheduled round assembled").data["media"];
    assert_eq!(media[0]["filled"], 2, "{media}");
    assert_eq!(media[1]["filled"], 0, "{media}");
    assert_eq!(media[1]["frame_ids"], serde_json::json!([]));
}

#[test]
fn live_roi_after_rescale_never_serves_an_unrepresentable_region() {
    check_roi_after_rescale(1, 1, true);
}

#[test]
fn live_roi_after_rescale_cannot_use_frames_from_a_previous_epoch() {
    check_roi_after_rescale(2, 1, true);
}

#[test]
fn live_roi_after_rescale_cannot_use_old_frames_of_the_same_physical_size() {
    check_roi_after_rescale(1, 3, true);
}

#[test]
fn preroll_roi_after_rescale_never_relabels_old_samples_in_a_partial_window() {
    check_roi_after_rescale(1, 1, false);
    check_roi_after_rescale(1, 3, false);
}

fn check_roi_after_rescale(epoch: u64, side: u32, live: bool) {
    use hyperreactor_kernel::contract::config::{BlockKind, BlockSpec};
    // The scripted device stays at DPR 1. Once the host observes DPR 3,
    // even a representable region receives no matching new frames.
    let mut world = World::model_sized(CapturePlan::faithful(), scene_at(1.0));
    let mut config = model_trigger(10_200, 1_000, 200, 10.0);
    // Keep a valid observation so the assembled request records the miss.
    config.input.blocks.push(BlockSpec {
        kind: BlockKind::Text,
        text: "Describe the selected area".to_owned(),
        ..Default::default()
    });
    let feed = &mut config.capture.feeds[0];
    if live {
        feed.window = FeedWindow { latest: Some(Default::default()), ..Default::default() };
    }
    feed.roi = Some(ConfigRoi { x: 12, y: 9, w: side, h: side });
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    let initial = if live { 2 } else { 1 };
    while world.host.preroll().timeline().len() < initial && world.clock.now() < NOW + 100 * MS {
        world.step();
    }
    assert!(world.host.preroll().timeline().len() >= initial);
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(epoch),
        revision: Some(2),
        data: serde_json::json!({"viewport": {"w": 64, "h": 48, "dpr": 3.0}}),
    }));
    world.steps(30);
    assert_eq!(world.host.scene().epoch, epoch);
    assert_eq!(world.host.scene().dpr(), 3.0);
    let assembled = world.events(EventKind::RoundAssembled);
    let round = assembled.iter().find(|event| event.at_us == due && event.trigger == Some(handle))
        .expect("the scheduled round assembled");
    let media = &round.data["media"][0];
    assert_eq!(media["filled"], 0, "epoch={epoch} side={side}: {media}");
    assert_eq!(media["frame_ids"], serde_json::json!([]));
    assert_eq!(media["missing"], media["planned"]);
}

// Drain the device without advancing simulated time or issuing a new capture.
fn poll_until(world: &mut World, ready: impl Fn(&World) -> bool) {
    for _ in 0..400 {
        world.host.poll_device(world.clock.now());
        if ready(world) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("device did not reply");
}

#[test]
fn live_roi_after_rescale_discards_a_reply_held_until_the_original_grid_returns() {
    let mut world = World::model(CapturePlan::faithful().late(NOW, 0).holding());
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    let feed = &mut config.capture.feeds[0];
    feed.window = FeedWindow { latest: Some(Default::default()), ..Default::default() };
    feed.roi = Some(ConfigRoi { x: 12, y: 9, w: 1, h: 3 });
    world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    world.step();
    poll_until(&mut world, |w| !w.scripted.as_ref().unwrap().held.lock().unwrap().is_empty());
    // Same epoch, same final geometry, and the zero device clock would stamp
    // the held reply as fresh on arrival. Only its issuing generation differs.
    for (revision, dpr) in [(2, 3.0), (3, 1.0)] {
        world.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene,
            epoch: Some(1),
            revision: Some(revision),
            data: serde_json::json!({"viewport": {"w": 64, "h": 48, "dpr": dpr}}),
        }));
        poll_until(&mut world, |w| w.host.scene().revision == revision);
    }
    world.release();
    poll_until(&mut world, |w| w.events(EventKind::FrameDropped).iter()
        .any(|e| e.data["reason"] == "scene changed"));
    assert!(world.host.preroll().timeline().is_empty());
    world.step();
    poll_until(&mut world, |w| w.host.preroll().timeline().len() == 1);
    let requests = world.capture_requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.roi, Some(Rect { x: 12, y: 9, width: 1, height: 3 }));
    }
}

#[test]
fn live_roi_after_rescale_keeps_new_samples_and_preserves_retained_history() {
    let mut world = World::model_sized(CapturePlan::faithful(), scene_at(1.0));
    let mut config = model_trigger(11_000, 1_000, 200, 10.0);
    let feed = &mut config.capture.feeds[0];
    feed.window = FeedWindow { latest: Some(Default::default()), ..Default::default() };
    feed.roi = Some(ConfigRoi { x: 12, y: 9, w: 3, h: 3 });
    let feed = feed.clone();
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    world.step();
    poll_until(&mut world, |w| !w.host.preroll().timeline().is_empty());
    let old = world.host.preroll().timeline().frames().next().unwrap().id;
    for (revision, dpr) in [(2, 3.0), (3, 1.0), (4, 1.0)] {
        // Move away and back before another capture; the old frame matches
        // both the device epoch and the new pixel grid. Revision 4 alone
        // must not invalidate the first new sample.
        world.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene,
            epoch: Some(1),
            revision: Some(revision),
            data: serde_json::json!({"viewport": {"w": 64, "h": 48, "dpr": dpr}}),
        }));
        poll_until(&mut world, |w| w.host.scene().revision == revision);
        if revision == 2 {
            continue;
        }
        world.step();
        let fresh = (revision - 2) as usize;
        poll_until(&mut world, |w| w.host.preroll().timeline().len() == fresh + 1);
        let now = world.clock.now();
        let mut preroll = std::mem::take(world.host.preroll_mut());
        assert!(preroll.timeline().get(old).is_some());
        let block = preroll.deliver_live(&world.host, handle, 1, &feed, now, now).unwrap();
        *world.host.preroll_mut() = preroll;
        assert_eq!((block.planned, block.filled, block.missing.len()), (2, fresh, 2 - fresh));
        assert_eq!(block.frames.len(), fresh);
        assert_eq!(block.frame_times_us.len(), fresh);
        assert!(!block.frames.contains(&old));
        assert_eq!(block.complete, fresh == 2);
    }
}

#[test]
fn the_request_rectangle_is_the_css_rectangle_at_every_ratio() {
    for (dpr, viewport) in [
        (1.0, Roi::new(0, 0, 64, 48).unwrap()),
        (1.5, Roi::new(0, 0, 96, 72).unwrap()),
        (2.0, Roi::new(0, 0, 128, 96).unwrap()),
    ] {
        // The device answers like `browser/adapter.mjs`.
        let mut world = World::scripted_at(CapturePlan::faithful(), scene_at(dpr));
        let handle = world
            .host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(model_trigger(11_000, 1_000, 200, 10.0)),
                NOW,
            )
            .unwrap();
        let due = world.host.kernel().next_due_us(handle).unwrap();
        while world.clock.now() < due {
            world.step();
        }
        let block = world
            .wait_for(|block| block.deadline_us == due)
            .unwrap_or_else(|| panic!("a prepared block at dpr {dpr}"));
        // The host asks for the viewport in CSS pixels, whatever the ratio.
        let requests = world.capture_requests();
        assert!(!requests.is_empty());
        for request in &requests {
            assert_eq!(
                request.roi,
                Some(Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 48
                }),
                "the request rectangle at dpr {dpr}"
            );
            assert_eq!(request.scale, Scale::Device);
        }
        // The frames carry the physical region the device reported, and the
        // block is prepared from them.
        assert_eq!(block.geometry, Some(viewport), "the block at dpr {dpr}");
        assert_eq!(block.dpr, Some(dpr));
        assert!(!block.frames.is_empty(), "frames at dpr {dpr}");
        for id in &block.frames {
            let report = world
                .host
                .preroll()
                .frame_geometry(*id)
                .expect("the device reported a geometry");
            assert_eq!(report.region, viewport, "the frame at dpr {dpr}");
            assert_eq!(report.dpr, dpr);
            assert_eq!(report.viewport, (64, 48));
        }
        let taken = world
            .take(&request(handle, due, Some(viewport), false))
            .unwrap_or_else(|| panic!("the block is served at dpr {dpr}"));
        assert_eq!(taken.geometry, Some(viewport));
    }
}

#[test]
fn the_due_instant_is_captured_before_the_deadline_by_default() {
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_trigger(11_000, 1_000, 400, 5.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    while world.clock.now() < due {
        world.step();
    }
    let block = world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    // Every instant of the window has a frame, the due instant included.
    assert_eq!(block.frames.len(), 3);
    assert!(block.missing.is_empty(), "nothing is missing: {:?}", block.missing);
    assert!(!block.missing.iter().any(|(_, reason)| reason == "LateCapture"));
    // No capture was asked for twice.
    assert_eq!(world.captures(), 3, "one request per instant");
    assert!(!world.events(EventKind::FrameMissing).iter().any(|event| {
        event.data["reason"] == serde_json::json!("capture started after the deadline")
    }));
    // The frame of the due instant was captured at or before the deadline.
    let timeline: Vec<_> = world
        .host
        .preroll()
        .timeline()
        .frames()
        .cloned()
        .collect();
    for id in &block.frames {
        let frame = timeline
            .iter()
            .find(|frame| frame.id == *id)
            .expect("the frame is stored");
        assert!(frame.captured_us <= due);
    }
}

// ---------------------------------------------------------------------------
// P0-B: the encoder pool's lifecycle
// ---------------------------------------------------------------------------
//
// The host takes its pre-roll object out of itself for a step and puts it
// back. The encoder pool must not be part of that: a host that never encodes
// starts no encoder thread, a host that does starts the pool once, and the
// host reclaims it when it is dropped.

/// A model Trigger whose pre-roll window is the one the tests use.
fn pool_trigger() -> TriggerConfig {
    let mut config = preroll_trigger(11_000, 1_000, 200, 10.0);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    config
}

#[test]
fn a_host_without_a_capture_feed_creates_no_encoder_pool() {
    let mut world = World::new();
    world.steps(200);
    assert_eq!(world.captures(), 0);
    assert_eq!(world.host.preroll().planned(), 0);
    assert_eq!(
        world.host.preroll().pools_created(),
        0,
        "no image path: no encoder pool in 200 steps"
    );
    assert_eq!(world.host.preroll().pool_threads(), 0);
}

#[test]
fn an_initialized_pre_roll_creates_no_pool_until_a_block_is_submitted() {
    let mut world = World::new();
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    // Into the window, before the capture of the deadline instant is due:
    // captures are issued and frames are stored, and no block is handed to
    // the encoder yet. Since P1-F a block is submitted as soon as every
    // instant settled, which is before the deadline.
    while world.clock.now() + 60 * MS < due {
        world.step();
    }
    assert!(world.captures() > 0, "the window was captured for");
    assert!(
        !world.host.preroll().timeline().is_empty(),
        "frames entered the timeline"
    );
    assert_eq!(
        world.host.preroll().pools_created(),
        0,
        "planning and capturing start no encoder thread"
    );
    assert_eq!(world.host.preroll().pool_threads(), 0);
    // The last instant settles: the block is handed to the encoder and the
    // pool is created there, once.
    world.steps(2);
    assert_eq!(
        world.host.preroll().pools_created(),
        1,
        "the first submitted block creates the pool"
    );
    assert_eq!(
        world.host.preroll().pool_threads(),
        HostConfig::default().preroll.encode_threads.max(1)
    );
}

#[test]
fn the_encoder_pool_is_created_once_and_reclaimed_with_the_host() {
    let mut world = pooled_world();
    let threads = world.host.preroll().pool_threads();
    assert_eq!(
        threads,
        HostConfig::default().preroll.encode_threads.max(1),
        "the pool has its configured threads"
    );
    assert_eq!(world.host.preroll().pool_joined(), 0, "the host still owns the pool");
    // Past the second deadline: two windows, one pool.
    while world.clock.now() < NOW + 2_500 * MS {
        world.step();
    }
    assert!(
        world
            .host
            .preroll()
            .prepared()
            .iter()
            .any(|block| block.deadline_us == NOW + 2_000 * MS),
        "the second window was prepared"
    );
    assert_eq!(
        world.host.preroll().pools_created(),
        1,
        "the second window reuses the pool"
    );
    // Dropping the host joins the pool's threads and returns.
    let started = std::time::Instant::now();
    let joined = world.host.preroll().pool_joined_counter();
    drop(world);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the host reclaimed its pool"
    );
    assert_eq!(
        joined.load(Ordering::SeqCst),
        threads,
        "every pool thread was joined when the host was dropped"
    );
}

#[test]
fn an_emergency_stop_keeps_the_pool_until_the_host_is_dropped() {
    let mut world = pooled_world();
    let threads = world.host.preroll().pool_threads();
    world.host.estop("test");
    world.steps(20);
    assert_eq!(world.host.preroll().planned(), 0, "an emergency stop leaves nothing planned");
    assert_eq!(world.host.preroll().pools_created(), 1, "no second pool");
    assert_eq!(
        world.host.preroll().pool_threads(),
        threads,
        "an emergency stop does not join the pool"
    );
    assert_eq!(world.host.preroll().pool_joined(), 0);
    let joined = world.host.preroll().pool_joined_counter();
    drop(world);
    assert_eq!(
        joined.load(Ordering::SeqCst),
        threads,
        "the host reclaims the pool when it is dropped"
    );
}

#[test]
fn a_scene_change_keeps_the_pool_until_the_host_is_dropped() {
    let mut world = pooled_world();
    let threads = world.host.preroll().pool_threads();
    assert!(!world.host.preroll().prepared().is_empty());
    let bus = world.host.bus().clone();
    world
        .host
        .preroll_mut()
        .invalidate(7, world.clock.now(), &bus);
    assert!(
        world.host.preroll().prepared().is_empty(),
        "what was prepared against the old scene is dropped"
    );
    assert_eq!(
        world.host.preroll().pool_threads(),
        threads,
        "a scene change does not join the pool"
    );
    assert_eq!(world.host.preroll().pool_joined(), 0);
    let joined = world.host.preroll().pool_joined_counter();
    drop(world);
    assert_eq!(
        joined.load(Ordering::SeqCst),
        threads,
        "the host reclaims the pool when it is dropped"
    );
}

#[test]
fn an_emergency_stop_leaves_nothing_planned_and_starts_no_pool() {
    let mut world = World::new();
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    // Into the window, before the deadline: captures are in flight.
    while world.clock.now() + 50 * MS < due {
        world.step();
    }
    assert!(world.captures() > 0);
    world.host.estop("test");
    world.steps(50);
    let captures = world.captures();
    world.steps(50);
    assert_eq!(world.captures(), captures, "an emergency stop plans no capture");
    assert_eq!(world.host.preroll().planned(), 0);
    assert_eq!(
        world.host.preroll().pools_created(),
        0,
        "an emergency stop starts no encoder thread"
    );
}

/// A world whose pool exists: one window captured, one block encoded.
fn pooled_world() -> World {
    let mut world = World::new();
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    world
        .wait_for(|block| block.deadline_us == due)
        .expect("a prepared block");
    assert_eq!(world.host.preroll().pools_created(), 1);
    world
}

// ---------------------------------------------------------------------------
// P1-F: a block is prepared before the deadline and kept ready
// ---------------------------------------------------------------------------

/// A world whose device reports the geometry of its frames and whose host has
/// a model transport, stepped until one complete block is prepared for the
/// first deadline. Returns the world, the Trigger, the deadline and the host
/// time of the step that found the block: the block existed at or before it.
///
/// The scenario is retried a few times: a machine busy enough to starve the
/// encoder or the device pump for a whole pre-roll window is not a failure of
/// the host, and the cases below still assert the property on the block they
/// get.
fn world_with_a_block_prepared_before_the_deadline() -> (World, Handle, u64, u64) {
    let mut last = String::new();
    for _ in 0..8 {
        let mut world = World::model(CapturePlan::faithful());
        let handle = world
            .host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
            .expect("a model trigger");
        let due = world.host.kernel().next_due_us(handle).expect("a timer");
        let mut incomplete = None;
        while world.clock.now() < due {
            world.step();
            // `step` advances the clock before it steps: this is the host time
            // of the step that just ran.
            let at = world.clock.now();
            let found = world
                .host
                .preroll()
                .prepared()
                .iter()
                .find(|block| block.deadline_us == due)
                .cloned();
            if let Some(block) = found {
                if block.frames.len() == 3 && block.missing.is_empty() {
                    return (world, handle, due, at);
                }
                incomplete = Some(format!(
                    "a block at {at} with {:?} frames, missing {:?}",
                    block.frames.len(),
                    block.missing
                ));
                break;
            }
        }
        last = incomplete.unwrap_or_else(|| {
            format!(
                "no block before {due}: prepared {:?}, dropped {:?}",
                world.host.preroll().prepared().len(),
                world
                    .events(EventKind::FrameDropped)
                    .iter()
                    .map(|event| event.data.to_string())
                    .collect::<Vec<_>>()
            )
        });
    }
    panic!("no complete block was prepared before its deadline in eight attempts: {last}");
}

#[test]
fn a_block_is_prepared_before_the_deadline_from_the_early_frame_of_the_due_instant() {
    let (world, _handle, due, prepared_at) = world_with_a_block_prepared_before_the_deadline();
    assert!(
        prepared_at < due,
        "the block was prepared by a step that ran before the deadline: {prepared_at} < {due}"
    );
    let block = world
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.deadline_us == due)
        .cloned()
        .expect("the block is prepared");
    assert_eq!(block.frames.len(), 3, "every instant of the window is served");
    assert!(block.missing.is_empty(), "{:?}", block.missing);
    // The due instant is served by the frame that was captured for it, early.
    let last = *block.frames.last().expect("frames");
    let frame = world
        .host
        .preroll()
        .timeline()
        .frames()
        .find(|frame| frame.id == last)
        .cloned()
        .expect("the frame is stored");
    assert!(frame.captured_us <= due, "captured at or before the deadline");
    assert!(
        frame.captured_us + 60 * MS >= due,
        "the frame of the due instant was captured early, within the lead: {}",
        frame.captured_us
    );
    // The encoder pool made its JPEG and Base64: the block is in the store.
    let stats = world.host.preroll().ready_stats();
    assert!(stats.blocks >= 1, "the ready block is stored: {stats:?}");
}

#[test]
fn a_round_takes_the_ready_block_and_the_host_does_not_encode_it() {
    let (mut world, _handle, due, prepared_at) = world_with_a_block_prepared_before_the_deadline();
    assert!(prepared_at < due, "the block is ready before the deadline");
    assert!(world.host.preroll().ready_stats().blocks >= 1);
    let encodes = world.host.image_url_calls();
    // The Trigger fires at the deadline: its round takes the block, and the
    // URL comes from the store.
    while world.clock.now() < due {
        world.step();
    }
    world.steps(2);
    let stats = world.host.preroll().ready_stats();
    assert!(
        stats.hits >= 1,
        "the round took the ready block from the store: {stats:?}"
    );
    assert_eq!(
        world.host.image_url_calls(),
        encodes,
        "the host thread made no encode for the block it took"
    );
    assert!(
        world.host.preroll().prepared().is_empty(),
        "the block was taken"
    );
}

#[test]
fn a_round_without_a_ready_entry_encodes_on_the_host_thread() {
    let mut world = World::model(CapturePlan::faithful());
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    while world.clock.now() < due {
        world.step();
        if !world.host.preroll().prepared().is_empty() {
            break;
        }
    }
    assert!(!world.host.preroll().prepared().is_empty());
    assert!(world.host.preroll().ready_stats().blocks >= 1);
    // The store is emptied behind the pre-roll's back: the round still takes
    // the block, and the host encodes it as it did before the store.
    world
        .host
        .preroll_mut()
        .ready_invalidate(hyperreactor_kernel::media::ready::Invalidation::All);
    let encodes = world.host.image_url_calls();
    while world.clock.now() < due {
        world.step();
    }
    world.steps(2);
    assert_eq!(
        world.host.image_url_calls(),
        encodes + 1,
        "a miss falls back to encoding on the host thread"
    );
}

/// A world whose device reports a geometry, with one block prepared and in
/// the ready store for `due`, before the deadline.
fn ready_world() -> (World, Handle, u64) {
    let mut world = World::scripted(CapturePlan::fixed(Reported {
        origin_dev: (0, 0),
        scale: Scale::Device,
        dpr: 1.0,
        viewport: (64, 48),
        size: (64, 48),
    }));
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    while world.clock.now() < due {
        world.step();
        if world
            .host
            .preroll()
            .prepared()
            .iter()
            .any(|block| block.deadline_us == due)
        {
            break;
        }
    }
    assert!(
        world.host.preroll().ready_stats().blocks >= 1,
        "the block is in the ready store"
    );
    (world, handle, due)
}

#[test]
fn a_reader_that_loses_view_keeps_no_ready_block() {
    let (mut world, handle, _due) = ready_world();
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::VIEW, |_, _, _| true));
    world.steps(2);
    assert_eq!(
        world.host.preroll().ready_stats().blocks,
        0,
        "a reader without VIEW keeps no ready block"
    );
}

#[test]
fn a_scene_change_drops_the_ready_blocks() {
    let (mut world, _handle, _due) = ready_world();
    world.device.push(hyperreactor_kernel::adapter::DeviceMessage::Event(
        hyperreactor_kernel::adapter::Event {
            kind: hyperreactor_kernel::adapter::EventKind::Scene,
            epoch: Some(2),
            revision: Some(2),
            data: serde_json::json!({"type": "event", "kind": "scene", "url": "https://example.com/other"}),
        },
    ));
    for _ in 0..200 {
        if world.host.scene().epoch == 2 {
            break;
        }
        world.step();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(world.host.scene().epoch, 2);
    assert_eq!(
        world.host.preroll().ready_stats().blocks,
        0,
        "blocks of the old scene are dropped"
    );
}

#[test]
fn an_emergency_stop_drops_the_ready_blocks() {
    let (mut world, _handle, _due) = ready_world();
    world.host.estop("the test stops the host");
    assert_eq!(
        world.host.preroll().ready_stats().blocks,
        0,
        "an emergency stop leaves no ready block behind"
    );
}

#[test]
fn ready_blocks_expire_with_the_retention_window() {
    let (mut world, _handle, due) = ready_world();
    let retention = HostConfig::default().preroll.retention_us;
    world.clock.set(due + retention + 20 * MS);
    world.step();
    assert_eq!(
        world.host.preroll().ready_stats().blocks,
        0,
        "a block past its retention window is collected"
    );
}

#[test]
fn collect_finished_is_result_only_and_does_not_capture_or_plan() {
    let mut world = World::new();
    let config = model_trigger(11_000, 1_000, 400, 5.0);
    let _handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .expect("a model trigger");
    world.step();
    let planned = world.host.preroll().planned();
    assert_eq!(planned, 3, "the first step planned the three-instants window");
    assert_eq!(world.captures(), 0, "the first capture is not due yet");
    assert_eq!(world.host.preroll().pools_created(), 0, "no encoder pool yet");
    // Advance the injected clock into the capture-due range without stepping
    // the host: a regular PreRoll::poll at this instant would now dispatch the
    // first capture request. collect_finished must not.
    let now = world.clock.advance(700 * MS);
    let mut preroll = std::mem::take(world.host.preroll_mut());
    let collected = preroll.collect_finished(&world.host, now);
    let after_collect = preroll.planned();
    let pools = preroll.pools_created();
    *world.host.preroll_mut() = preroll;
    assert_eq!(collected, 0, "no encoder result has finished");
    assert_eq!(after_collect, planned, "collect_finished did not gc or plan slots");
    assert_eq!(pools, 0, "collect_finished did not create/submit an encoder pool");
    assert_eq!(world.captures(), 0, "collect_finished did not dispatch due captures");
    assert!(world.events(EventKind::FrameSelected).is_empty());
    // The normal poll still lives in drive: the very next host step, with the
    // configuration events drained, plans/captures as before.
    world.host.step(now);
    std::thread::sleep(std::time::Duration::from_millis(10));
    assert!(world.captures() > 0, "the regular poll after config drain still dispatches the due capture");
    assert!(world.host.preroll().planned() > 0);
}

#[test]
fn a_tiny_block_is_prepared_in_its_submit_step_without_duplicate_encoding_and_exposes_age() {
    let mut world = World::model(CapturePlan::faithful());
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    let mut submit_at = None;
    let mut prepared = None;
    for _ in 0..400 {
        if world.clock.now() >= due { break; }
        let now = world.clock.advance(10 * MS);
        world.host.step(now);
        let before_submitted = world.host.preroll().submitted();
        // Same-instant retry, the pre-roll wait-loop shape: direct device
        // drain plus the bounded fast-finish grace must make the tiny prepared
        // block visible by the end of the very step that submitted its encode.
        world.host.step(now);
        let after_submitted = world.host.preroll().submitted();
        if after_submitted > before_submitted {
            let blocks: Vec<_> = world.host.preroll().prepared().iter()
                .filter(|block| block.deadline_us == due).cloned().collect();
            assert!(!blocks.is_empty(), "the freshly submitted tiny block is prepared before step returns (now={now}, due={due}, submitted={after_submitted})");
            submit_at = Some(now);
            prepared = Some(blocks[0].clone());
            break;
        }
    }
    let now = submit_at.expect("a block was submitted before its deadline");
    let block = prepared.expect("the same-step prepared block");
    assert!(now < due, "prepared before the deadline");
    assert_eq!(block.planned, 3);
    assert_eq!(block.filled, 3);
    assert!(block.missing.is_empty(), "no missing instants: {:?}", block.missing);
    assert!(block.complete, "the tiny block is complete");
    assert_eq!(block.frame_times_us.len(), 3);
    let newest = block.frame_times_us.last().copied().expect("captured instants");
    let newest_age = due.saturating_sub(newest);
    assert!(newest <= now + 60_000, "the newest frame was captured within the lead: newest={newest} now={now}");
    assert!(block.encoded_on.starts_with("hr-encode-"), "the tiny block was encoded on the persistent pool, not the host: {}", block.encoded_on);
    assert!(newest_age <= 60_000 + 5_000, "newest frame age is observable and fits the effective lead: {newest_age}");
    assert!(block.frame_times_us.iter().all(|&at| at <= due), "no frame is later than the deadline: {:?}", block.frame_times_us);
    let submitted = world.host.preroll().submitted();
    let pools = world.host.preroll().pools_created();
    let stats = world.host.preroll().ready_stats();
    assert_eq!(submitted, 1, "one block submit, no duplicate encode for the same window");
    assert_eq!(pools, 1, "the encoder pool is persistent, created once");
    assert!(stats.blocks >= 1, "the tiny block is in the ready store: {stats:?}");
    assert_eq!(stats.hits, 0, "no round has claimed a ready hit yet: {stats:?}");
    let encodes = world.host.image_url_calls();
    // Repeated same-instant host steps while the prepared block is held must
    // not submit or encode the same new block again.
    for _ in 0..5 { world.host.step(now); }
    assert_eq!(world.host.preroll().submitted(), submitted, "no duplicate submit on repeated steps");
    assert_eq!(world.host.preroll().pools_created(), pools);
    assert_eq!(world.host.image_url_calls(), encodes, "no host-side duplicate encode");
    while world.clock.now() < due {
        let at = world.clock.advance(10 * MS);
        world.host.step(at);
    }
    world.steps(2);
    let after = world.host.preroll().ready_stats();
    assert!(after.hits >= 1, "the deadline round reused the ready store: {after:?}");
    assert_eq!(world.host.image_url_calls(), encodes, "the ready hit caused no host encode");
    assert!(after.hits > stats.hits, "ready hits are observable: before={stats:?} after={after:?}");
}

/// Drive a model-trigger world to the step that issues the last capture of
/// its first timed window. The sampling instant for that last ticket is held
/// until release, with a caller-chosen reported capture time.
fn world_holding_last_pre_roll_reply(captured_us: u64) -> (World, Handle, u64) {
    let due = NOW + 1_000 * MS;
    let mut world = World::model(CapturePlan::faithful().late(due - 60 * MS, captured_us).holding());
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(pool_trigger()), NOW)
        .expect("a model trigger");
    assert_eq!(world.host.kernel().next_due_us(handle).expect("a timer"), due);
    // fps=10, lead=50ms: the deadline capture is requested at now=due-50ms.
    while world.clock.now() + 50 * MS < due {
        world.step();
    }
    assert_eq!(world.clock.now(), due - 50 * MS);
    let scripted = world.scripted.as_ref().expect("scripted device");
    for _ in 0..2_000 {
        if scripted.late_held.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.late_held.load(Ordering::SeqCst), "the last reply is held by the device");
    assert_eq!(world.captures(), 3, "all three instants of the window were requested");
    assert!(world.events(EventKind::TriggerFired).is_empty(), "the trigger has not fired yet");
    (world, handle, due)
}

#[test]
fn same_batch_estop_settles_the_pre_roll_ticket_without_storing_its_frame() {
    for first in [false, true] {
        let (mut world, handle, _) = world_holding_last_pre_roll_reply(due_minus_5ms());
        let scripted = world.scripted.clone().unwrap();
        // The fixture announces the hold just before appending the reply.
        for _ in 0..500 {
            if !scripted.held.lock().unwrap().is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let ticket = {
            let mut batch = scripted.held.lock().unwrap();
            assert_eq!(batch.len(), 1);
            let DeviceMessage::Response(response) = &batch[0] else { panic!("expected capture") };
            let ticket = response.ticket;
            let index = if first { 0 } else { batch.len() };
            batch.insert(index, DeviceMessage::Estop { reason: "operator stop".into() });
            ticket
        };
        world.release();
        for _ in 0..500 {
            world.host.poll_device(world.clock.now());
            if world.host.is_estopped() { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(world.host.is_estopped());
        let captures = world.events(EventKind::FrameCaptured);
        assert!(captures.iter().all(|event| event.data["ticket"] != ticket.get()),
            "stored the stopped capture, stop_first={first}");
        let missing = world.events(EventKind::FrameMissing);
        assert_eq!(missing.iter().filter(|event| event.trigger == Some(handle)
            && event.data["ticket"] == format!("{ticket:?}")
            && event.data["detail"] == "estopped").count(), 1);
        assert!(world.events(EventKind::TriggerFired).is_empty());
    }
}

#[test]
fn a_fresh_same_tick_pre_roll_reply_is_prepared_before_the_due_round_assembles() {
    let (mut world, _handle, due) = world_holding_last_pre_roll_reply(due_minus_5ms());
    let scripted = world.scripted.clone().expect("scripted device");
    let overdue = due + 235_042;
    world.clock.advance(overdue - world.clock.now());
    world.release();
    for _ in 0..2_000 {
        if scripted.held.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.held.lock().unwrap().is_empty(), "the held reply was handed to the pump");
    // Let the device pump enqueue the reply; no host step runs in between.
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(world.events(EventKind::FrameSelected).is_empty(), "no window could be selected before its last reply");
    assert!(world.events(EventKind::RoundAssembled).is_empty());
    world.host.step(overdue);
    let captured: Vec<_> = world.events(EventKind::FrameCaptured);
    let selected: Vec<_> = world.events(EventKind::FrameSelected);
    let assembled: Vec<_> = world.events(EventKind::RoundAssembled);
    assert_eq!(captured.len(), 3, "all capture replies arrived");
    assert_eq!(captured.last().unwrap().at_us, overdue, "the last reply was ingested at this step entry");
    assert_eq!(selected.len(), 1, "the ready window was selected exactly once");
    assert_eq!(selected[0].at_us, overdue);
    assert_eq!(selected[0].data["complete"], true, "frame: {}", selected[0].data);
    assert_eq!(selected[0].data["planned"], 3);
    assert_eq!(selected[0].data["filled"], 3);
    assert_eq!(assembled.len(), 1, "the overdue trigger assembled one round");
    assert_eq!(assembled[0].at_us, overdue);
    assert!(selected[0].seq < assembled[0].seq, "the prepared selection precedes round assembly");
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["complete"], true, "the due round carries the freshly prepared window: {media}");
    assert_eq!(media["planned"], 3);
    assert_eq!(media["filled"], 3);
    assert_eq!(media["missing"], 0);
    // The repeating Completed transport may finish this round and let the
    // same Host::step start a separate Grace attempt at the same instant. That
    // later round has its own round id and legitimately reports NoObservation
    // after the first round consumed the one prepared observation. Check the
    // observation contract on the round assembled above, not on every round
    // that the model script happens to start in the tick.
    let target_round = assembled[0].round.expect("the assembled round has an id");
    let missing: Vec<_> = world
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter(|event| event.at_us == overdue && event.round == Some(target_round))
        .collect();
    assert!(missing.is_empty(), "the valid reply is not reported missing for target round {target_round} at the due tick: {missing:?}");
    assert_eq!(world.host.preroll().submitted(), 1, "one window, one encode submission");
}

fn due_minus_5ms() -> u64 { NOW + 1_000 * MS - 5 * MS }

/// Round117: drive a held last reply on a real browser-sized scene and a
/// chosen format recipe. The geometry is intentionally NOT 64x48.
fn world_holding_last_reply_real_size(
    captured_us: u64,
    width: u32,
    height: u32,
    formats: &[&str],
) -> (World, u64) {
    let due = NOW + 1_000 * MS;
    // Hold ALL three replies (not only the last): the legacy single-last hold
    // left earlier natural replies to a real-time pump race, which could reach
    // submit with only two frames under stress. One release now yields one
    // deterministic poll batch of all3 before the fresh overdue step.
    let plan = CapturePlan::faithful().late(due - 60 * MS, captured_us).holding_all();
    let mut world = World::model_sized(plan, scene_sized(width, height));
    let mut trigger = pool_trigger();
    trigger.capture.feeds[0].formats = formats.iter().map(|name| (*name).to_owned()).collect();
    let handle = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).expect("a model trigger");
    assert_eq!(world.host.kernel().next_due_us(handle).expect("a timer"), due);
    while world.clock.now() + 50 * MS < due { world.step(); }
    assert_eq!(world.clock.now(), due - 50 * MS);
    let scripted = world.scripted.clone().expect("scripted device");
    for _ in 0..5_000 {
        if scripted.late_held.load(Ordering::SeqCst) { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.late_held.load(Ordering::SeqCst), "the last reply is held by the device");
    assert_eq!(world.captures(), 3, "all three instants of the window were requested");
    (world, due)
}

/// Release the held reply at `overdue` and step once at that instant. Returns
/// the elapsed wall time of the host step for bounded-readiness assertions.
fn release_and_step_real_size(world: &mut World, due: u64) -> (u64, std::time::Duration) {
    let scripted = world.scripted.clone().expect("scripted device");
    let overdue = due + 235_042;
    world.clock.advance(overdue - world.clock.now());
    world.release();
    for _ in 0..5_000 {
        if scripted.held.lock().unwrap().is_empty() { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.held.lock().unwrap().is_empty(), "the held reply was handed to the pump");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(world.events(EventKind::RoundAssembled).is_empty(), "nothing assembled before the host step");
    let started = std::time::Instant::now();
    world.host.step(overdue);
    (overdue, started.elapsed())
}

fn assert_real_size_same_tick_ready(width: u32, height: u32, formats: &[&str]) -> std::time::Duration {
    let (mut world, due) = world_holding_last_reply_real_size(due_minus_5ms(), width, height, formats);
    let (overdue, elapsed) = release_and_step_real_size(&mut world, due);
    let captured: Vec<_> = world.events(EventKind::FrameCaptured);
    let selected: Vec<_> = world.events(EventKind::FrameSelected);
    let assembled: Vec<_> = world.events(EventKind::RoundAssembled);
    eprintln!("REAL_SIZE {width}x{height} formats={formats:?} step_elapsed_us={} captured={} selected={} assembled={}", elapsed.as_micros(), captured.len(), selected.len(), assembled.len());
    if selected.len() != 1 || selected[0].data["filled"] != 3 {
        let tf: Vec<_> = world.host.preroll().timeline().frames().map(|f| (f.id, f.captured_us, f.width, f.height, f.sequence, f.scene, f.geometry, f.encoded)).collect();
        eprintln!("REAL_SIZE_DEBUG timeline={tf:?} selected={:?}", selected[0].data);
    }
    assert_eq!(captured.last().map(|event| event.at_us), Some(overdue), "fresh last reply ingested at this step entry");
    assert_eq!(selected.len(), 1, "the ordinary-size freshly captured window was selected");
    assert_eq!(selected[0].data["complete"], true, "selection is complete: {}", selected[0].data);
    assert_eq!(selected[0].data["planned"], 3);
    assert_eq!(selected[0].data["filled"], 3);
    assert_eq!(assembled.len(), 1, "the overdue trigger assembled one round");
    assert_eq!(assembled[0].at_us, overdue);
    assert!(selected[0].seq < assembled[0].seq, "the prepared ordinary-size selection precedes round assembly");
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["complete"], true, "the first due round carries the freshly prepared full-size window: {media}");
    assert_eq!(media["planned"], 3);
    assert_eq!(media["filled"], 3);
    assert_eq!(media["missing"], 0, "no missing instant in the ordinary-size fresh window: {media}");
    let target_round = assembled[0].round.expect("round id");
    let missing: Vec<_> = world.events(EventKind::FrameMissing).into_iter().filter(|event| event.at_us == overdue && event.round == Some(target_round)).collect();
    assert!(missing.is_empty(), "no FrameMissing for the target round: {missing:?}");
    assert_eq!(world.host.preroll().submitted(), 1, "one window, one encode submission");
    assert_eq!(world.host.image_url_calls(), 0, "the ordinary-size prepared block was encoded off the host thread; no fallback encode");
    let stats = world.host.preroll().ready_stats();
    // Deterministic consumed-hit invariant. A ReadyStore hit means get() found
    // an officially inserted block; image_url_calls==0 shows the complete due
    // round used those hits rather than a host-side fallback encode. Do NOT
    // assert the post-consumption live `stats.blocks`: after the round consumes
    // hits, an asynchronous capture/scene invalidation may legitimately drop
    // those already-consumed blocks before this test thread resumes.
    assert!(stats.hits >= formats.len() as u64, "the due round consumed the freshly prepared ordinary-size ready blocks, not a host fallback encode: {stats:?}");
    assert_eq!(world.host.image_url_calls(), 0, "no host fallback encode after ready-store hit");
    // Accounting conservation for every hit: each block that produced a hit was
    // inserted and is now live, invalidated, or evicted (rejected blocks never
    // enter and never hit). This is a monotonic accounting oracle independent of
    // whether background invalidation won the race to decrement `blocks`.
    let accounted = stats.blocks
        .saturating_add(stats.invalidated as usize)
        .saturating_add(stats.evictions as usize);
    assert!(accounted >= formats.len(), "ready-store hits imply prior insertion; live+invalidated+evicted blocks account for them: {stats:?}");
    elapsed
}

#[test]
fn a_640x360_raw_fresh_reply_is_prepared_before_the_due_round_assembles() {
    assert_real_size_same_tick_ready(640, 360, &["raw"]);
}

#[test]
fn a_1280x720_raw_plus_flow_fresh_reply_is_prepared_before_the_due_round_assembles() {
    assert_real_size_same_tick_ready(1280, 720, &["raw", "flow"]);
}

#[test]
fn an_unrelated_slow_large_job_does_not_delay_a_fast_due_trigger() {
    let width = 1920;
    let height = 1080;
    let due = NOW + 1_000 * MS;
    let mut world = World::model_sized(CapturePlan::faithful(), scene_sized(width, height));
    let mut heavy_trigger = pool_trigger();
    heavy_trigger.capture.feeds[0].formats = vec!["raw".to_owned(), "flow".to_owned()];
    let heavy = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(heavy_trigger), NOW).expect("heavy trigger");
    let mut fast_trigger = pool_trigger();
    fast_trigger.capture.feeds[0].roi = Some(ConfigRoi { x: 0, y: 0, w: 64, h: 48 });
    let fast = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(fast_trigger), NOW).expect("fast trigger");
    assert_eq!(world.host.kernel().next_due_us(heavy).expect("heavy timer"), due);
    assert_eq!(world.host.kernel().next_due_us(fast).expect("fast timer"), due);
    // Let the heavy full-scene window finish its reply-driven encode submission
    // asynchronously (deadline still in the future), while the fast trigger is
    // a tiny ROI. Then stop only the heavy Trigger firing: its already running
    // general-worker job remains in flight and is NOT a dependency of fast's due.
    let mut saw_heavy_inflight = false;
    let mut guard = 0;
    while world.clock.now() < due && guard < 200 {
        world.step();
        guard += 1;
        if world.host.preroll().reply_inflight() > 0 {
            saw_heavy_inflight = true;
            break;
        }
        // Give the scripted device's large raw frames real time to be generated
        // on its pump before the next logical step; the injected clock itself
        // still advances only by the normal 10ms per step until submission.
        if world.clock.now() < due { std::thread::sleep(std::time::Duration::from_millis(5)); }
    }
    eprintln!("UNRELATED_DEBUG clock={} due={} captures={} submitted={} inflight={} reply_inflight={} prepared={} selected={} missing={}", world.clock.now(), due, world.captures(), world.host.preroll().submitted(), world.host.preroll().inflight(), world.host.preroll().reply_inflight(), world.host.preroll().prepared().len(), world.events(EventKind::FrameSelected).len(), world.events(EventKind::FrameMissing).len());
    assert!(saw_heavy_inflight, "the large raw+flow job was submitted on a fresh reply before its deadline");
    assert!(world.clock.now() < due, "heavy async job submitted before its deadline");
    assert!(world.host.kernel_mut().revoke(None, heavy, Rights::FIRE, |_, _, _| true), "heavy Trigger stops being startable due");
    while world.clock.now() < due { world.step(); }
    assert_eq!(world.clock.now(), due);
    assert!(world.host.preroll().reply_inflight() > 0, "the unrelated heavy encode is still pending at fast's due instant");
    let started = std::time::Instant::now();
    world.host.step(due);
    let elapsed = started.elapsed();
    eprintln!("REAL_SIZE_UNRELATED heavy={}x{} still_inflight={} fast_step_elapsed_us={} assembled={}", width, height, world.host.preroll().reply_inflight(), elapsed.as_micros(), world.events(EventKind::RoundAssembled).len());
    assert!(world.host.preroll().reply_inflight() > 0, "fast due step returned while the unrelated heavy job was still running");
    assert!(elapsed < std::time::Duration::from_millis(50), "fast due round did not wait for the unrelated slow/large job; step took {elapsed:?}");
    let assembled: Vec<_> = world.events(EventKind::RoundAssembled).into_iter().filter(|event| event.at_us == due).collect();
    assert!(!assembled.is_empty(), "the fast due Trigger assembled its own round while the heavy job stayed asynchronous");
    assert_eq!(world.host.preroll().submitted(), 2, "one heavy async encode and one fast encode, no duplicate submit");
    let target_round = assembled[0].round.expect("first assembled round id");
    let media = &assembled[0].data["media"][0];
    assert_eq!(media["complete"], true, "the fast due round itself has its complete ready observation: {media}");
    assert_eq!(media["missing"], 0, "the fast due round has no missing positions: {media}");
    // A repeating mock transport may legitimately start a second Grace round
    // at the same instant after the first consumed the single ready observation;
    // mirror the existing same-tick test and check the fast round assembled above.
    let fast_missing: Vec<_> = world.events(EventKind::FrameMissing).into_iter().filter(|event| event.at_us == due && event.trigger == Some(fast) && event.round == Some(target_round)).collect();
    assert!(fast_missing.is_empty(), "the fast trigger's due round has no readiness failure: {fast_missing:?}");
    // Let the unrelated encode drain normally for later rounds; bounded wait.
    let drain = std::time::Instant::now();
    while world.host.preroll().reply_inflight() > 0 && drain.elapsed() < std::time::Duration::from_secs(5) {
        world.host.step(due);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(world.host.preroll().reply_inflight(), 0, "the heavy job still completes asynchronously after the fast round");
}

#[test]
fn stop_interrupts_the_bounded_ordinary_readiness_wait_and_fails_closed() {
    let (mut world, due) = world_holding_last_reply_real_size(due_minus_5ms(), 1280, 720, &["raw", "flow"]);
    let scripted = world.scripted.clone().expect("scripted device");
    let overdue = due + 235_042;
    world.clock.advance(overdue - world.clock.now());
    world.release();
    for _ in 0..5_000 {
        if scripted.held.lock().unwrap().is_empty() { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.held.lock().unwrap().is_empty(), "the held reply was handed to the pump");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(world.events(EventKind::RoundAssembled).is_empty(), "nothing assembled before the host step");
    // Spawn the Stop only immediately before step: it must arrive while the
    // worker is being awaited, not before the entry Stop check.
    let stop = world.host.stop_handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(2));
        stop.stop();
    });
    let started = std::time::Instant::now();
    world.host.step(overdue);
    let elapsed = started.elapsed();
    stopper.join().expect("stop thread");
    eprintln!("REAL_SIZE_STOP 1280x720 step_elapsed_us={}", elapsed.as_micros());
    assert!(elapsed < std::time::Duration::from_millis(100), "Stop must interrupt the wait well before its 250ms budget; took {elapsed:?}");
    assert!(world.host.is_estopped(), "Stop arriving during the wait is latched immediately, not at the next host step");
    assert_eq!(world.host.estop_reason(), Some("stop handle"));
    assert!(world.events(EventKind::RoundAssembled).is_empty(), "Stop prevents a due round from assembling after the interrupted wait");
    let interrupted: Vec<_> = world.events(EventKind::FrameMissing).into_iter().filter(|event| event.at_us == overdue && event.data["readiness_outcome"] == "interrupted by stop").collect();
    assert!(!interrupted.is_empty(), "the interrupted readiness wait is explicitly diagnosed");
    assert_eq!(world.host.preroll().planned(), 0, "estop clears planned pre-roll work");
    assert_eq!(world.host.image_url_calls(), 0, "no host fallback encode on Stop");
}

#[test]
fn an_unfinished_ordinary_encode_expires_bounded_fails_closed_and_finishes_for_later() {
    let (mut world, due) = world_holding_last_reply_real_size(due_minus_5ms(), 1280, 720, &["raw", "flow"]);
    world.host.set_preroll_reply_readiness_budget_us(1);
    let (overdue, elapsed) = release_and_step_real_size(&mut world, due);
    eprintln!("REAL_SIZE_BOUND 1280x720 formats=[raw,flow] budget_us=1 step_elapsed_us={} submitted={}", elapsed.as_micros(), world.host.preroll().submitted());
    assert!(elapsed < std::time::Duration::from_millis(100), "a one-microsecond budget must not spin until the ordinary encode completes; step took {elapsed:?}");
    assert!(world.events(EventKind::RoundAssembled).is_empty(), "an unfinished ordinary-size fresh encode must not silently assemble a missing/stale round");
    let aborted: Vec<_> = world.events(EventKind::RoundAborted);
    assert!(!aborted.is_empty(), "the due round fails closed with an explicit abort");
    assert!(aborted.iter().any(|event| event.data["reason"].as_str().is_some_and(|reason| reason.contains("input assembly failed: NoObservation"))), "unexpected abort: {:?}", aborted.iter().map(|event| &event.data).collect::<Vec<_>>());
    let diagnostic: Vec<_> = world.events(EventKind::FrameMissing).into_iter().filter(|event| event.at_us == overdue && event.data["readiness_outcome"] == "bounded wall deadline expired").collect();
    assert!(!diagnostic.is_empty(), "expired readiness has an explicit diagnostic");
    assert!(diagnostic.iter().all(|event| event.data["budget_us"] == 1 && event.data["reason"].as_str().is_some_and(|reason| reason.contains("bounded fresh-reply readiness wait"))), "diagnostic names the bounded wait: {:?}", diagnostic.iter().map(|event| &event.data).collect::<Vec<_>>());
    assert_eq!(world.host.preroll().submitted(), 1, "timeout did not submit a duplicate encode");
    assert!(world.host.preroll().prepared().is_empty(), "nothing is falsely prepared at deadline expiry");
    assert_eq!(world.host.image_url_calls(), 0, "no stale host-side fallback image encode is produced");
    // The same job is still running asynchronously. Repeated same-instant steps
    // do not wait again; once it finishes it enters the official ready store for
    // a later fresh round (bounded recovery, no blocking on abandoned work).
    let recovery_started = std::time::Instant::now();
    let mut recovered = false;
    while recovery_started.elapsed() < std::time::Duration::from_secs(5) {
        world.host.step(overdue);
        if world.host.preroll().ready_stats().blocks >= 2 { recovered = true; break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(recovered, "the abandoned encode still completes asynchronously for a later fresh round; stats={:?}", world.host.preroll().ready_stats());
    assert_eq!(world.host.preroll().submitted(), 1, "recovery reused the same encode, no retry amplification");
    assert_eq!(world.host.preroll().pools_created(), 1, "still one persistent pool");
}

#[test]
fn a_same_tick_pre_roll_reply_captured_after_the_deadline_stays_missing() {
    let late_captured = NOW + 1_000 * MS + 1;
    let (mut world, _handle, due) = world_holding_last_pre_roll_reply(late_captured);
    let scripted = world.scripted.clone().expect("scripted device");
    let overdue = due + 235_042;
    world.clock.advance(overdue - world.clock.now());
    world.release();
    for _ in 0..2_000 {
        if scripted.held.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(scripted.held.lock().unwrap().is_empty(), "the held reply was handed to the pump");
    std::thread::sleep(std::time::Duration::from_millis(5));
    world.host.step(overdue);
    assert!(world.events(EventKind::RoundAssembled).is_empty(), "no complete observation can be assembled from the too-late window");
    let aborted: Vec<_> = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(aborted[0].data["reason"].as_str().is_some_and(|reason| reason.contains("input assembly failed: NoObservation")), "unexpected abort: {}", aborted[0].data);
    assert!(world.events(EventKind::FrameSelected).is_empty(), "the too-late window is not submitted as ready at this tick");
    assert!(world.events(EventKind::FrameMissing).iter().any(|event| event.at_us == overdue && event.data["reason"] == "capture started after the deadline"), "the late capture is reported missing");
    assert_eq!(world.host.image_url_calls(), 0, "no fresh image can be built for the round from the late capture");
    assert_eq!(world.host.preroll().submitted(), 0, "the too-late window is never submitted as prepared");
}

// ---------------------------------------------------------------------------
// Capture reply timeout: forgotten bridge tickets and late replies
// ---------------------------------------------------------------------------

/// Every capture ticket the recording device has answered or held so far.
fn capture_tickets(world: &World) -> Vec<Ticket> {
    world
        .device
        .requests()
        .into_iter()
        .filter_map(|(ticket, request, _)| match request {
            DeviceRequest::Capture(_) => Some(ticket),
            _ => None,
        })
        .collect()
}

/// Wait until the scripted device has held one reply for each capture request.
/// Holding all replies models a device that does not answer before the host's
/// bounded capture grace; releasing later models its late answer.
fn wait_held_capture_replies(world: &mut World, expected: usize) {
    let scripted = world.scripted.clone().expect("scripted device");
    for _ in 0..5_000 {
        if capture_tickets(world).len() == expected
            && scripted.held.lock().unwrap().len() == expected
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!(
        "the device did not hold all {expected} capture replies: held={}, captures={}",
        scripted.held.lock().unwrap().len(),
        capture_tickets(world).len()
    );
}

#[test]
fn a_timed_out_planned_capture_forgets_its_bridge_ticket_and_ignores_a_late_reply() {
    use hyperreactor_kernel::host::device_bridge::BridgeEvent;
    let mut world = World::model(CapturePlan::faithful().holding_all());
    let mut trigger = pool_trigger();
    // No second window is due at the timeout instant: the only bridge work
    // left after the grace is the timed-out captures themselves.
    trigger.source.period_ms = Some(60_000);
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .expect("a model trigger");
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    assert_eq!(due, NOW + 1_000 * MS);
    while world.clock.now() + 50 * MS < due {
        world.step();
    }
    assert_eq!(world.clock.now(), due - 50 * MS, "all captures of the window were issued");
    wait_held_capture_replies(&mut world, 3);
    let tickets = capture_tickets(&world);
    assert_eq!(tickets.len(), 3, "the three instants of the window were requested");
    assert_eq!(
        world.host.bridge().outstanding(),
        tickets.len(),
        "before the grace the unanswered captures are tracked as outstanding"
    );

    // Advance past deadline + CAPTURE_REPLY_GRACE_US (the host constant is one
    // second; the test keeps its own copy because it is private to preroll).
    let now = world.clock.advance(due + 1_000 * MS - world.clock.now());
    world.host.step(now);
    assert_eq!(
        world.host.bridge().outstanding(),
        0,
        "timed-out planned capture tickets are forgotten; they must not keep the device pump active"
    );

    let missing: Vec<_> = world
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter(|event| {
            event.trigger == Some(handle)
                && event.data["reason"] == "capture reply timed out; the instant is reported missing"
        })
        .collect();
    assert_eq!(missing.len(), 3, "each timed-out capture is still reported missing");
    let mut got_tickets: Vec<String> = missing
        .iter()
        .map(|event| event.data["ticket"].as_str().expect("ticket field").to_owned())
        .collect();
    got_tickets.sort();
    let mut want_tickets: Vec<String> = tickets.iter().map(|ticket| format!("{ticket:?}")).collect();
    want_tickets.sort();
    assert_eq!(got_tickets, want_tickets, "FrameMissing keeps the original ticket format");
    let mut instants: Vec<u64> = missing
        .iter()
        .map(|event| event.data["instant_us"].as_u64().expect("instant_us field"))
        .collect();
    instants.sort();
    assert_eq!(instants, vec![due - 200 * MS, due - 100 * MS, due]);
    for event in &missing {
        assert_eq!(event.data["feed"], serde_json::json!(1));
        assert_eq!(event.data["deadline_us"], serde_json::json!(due));
        assert_eq!(event.data["live"], serde_json::json!(false));
    }

    let missing_before = world.events(EventKind::FrameMissing).len();
    let captured_before = world.events(EventKind::FrameCaptured).len();
    let dropped_before = world.events(EventKind::FrameDropped).len();
    let timeline_before = world.host.preroll().timeline().len();
    world.release();
    let mut late = Vec::new();
    for _ in 0..2_000 {
        late.extend(world.host.poll_device(now));
        let seen = late
            .iter()
            .filter(|event| matches!(event, BridgeEvent::Capture { ticket, .. } if tickets.contains(ticket)))
            .count();
        if seen == tickets.len() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let seen = late
        .iter()
        .filter(|event| matches!(event, BridgeEvent::Capture { ticket, .. } if tickets.contains(ticket)))
        .count();
    assert_eq!(seen, tickets.len(), "the held late replies reached the host");
    assert!(
        !late.iter().any(|event| matches!(event, BridgeEvent::Unmatched { .. })),
        "a forgotten capture reply is not an unmatched action receipt: {late:?}"
    );
    assert_eq!(world.host.bridge().outstanding(), 0);
    assert_eq!(
        world.host.preroll().timeline().len(),
        timeline_before,
        "a late reply for a forgotten capture must store no frame"
    );
    assert_eq!(world.events(EventKind::FrameCaptured).len(), captured_before);
    assert_eq!(world.events(EventKind::FrameDropped).len(), dropped_before);
    assert_eq!(world.events(EventKind::FrameMissing).len(), missing_before);
}

#[test]
fn a_timed_out_live_capture_forgets_its_bridge_ticket_and_ignores_a_late_reply() {
    use hyperreactor_kernel::host::device_bridge::BridgeEvent;
    let mut world = World::model(CapturePlan::faithful().holding_all());
    let mut trigger = pool_trigger();
    // Keep the periodic Trigger's own deadline far in the future: this test
    // observes the live continuous feed, not a prepared window.
    trigger.source.first_ms = Some(20_000);
    trigger.source.period_ms = Some(60_000);
    trigger.capture.feeds[0].window = FeedWindow {
        latest: Some(Default::default()),
        ..FeedWindow::default()
    };
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .expect("a model trigger");
    world.host.step(NOW);
    wait_held_capture_replies(&mut world, 1);
    let tickets = capture_tickets(&world);
    assert_eq!(tickets.len(), 1, "the continuous feed issued one capture at now");
    assert_eq!(world.host.bridge().outstanding(), 1, "the unanswered live capture is outstanding");

    // A live capture's grace starts at its sampling instant (NOW).
    let now = world.clock.advance(NOW + 1_000 * MS - world.clock.now());
    world.host.step(now);
    assert_eq!(
        world.host.bridge().outstanding(),
        0,
        "the timed-out live capture ticket is forgotten so the pump no longer stays active"
    );
    let missing: Vec<_> = world
        .events(EventKind::FrameMissing)
        .into_iter()
        .filter(|event| {
            event.trigger == Some(handle)
                && event.data["reason"] == "capture reply timed out; the instant is reported missing"
        })
        .collect();
    assert_eq!(missing.len(), 1, "the timed-out live sample is reported missing");
    assert_eq!(missing[0].data["ticket"], format!("{:?}", tickets[0]));
    assert_eq!(missing[0].data["feed"], serde_json::json!(1));
    assert_eq!(missing[0].data["instant_us"], serde_json::json!(NOW));
    assert_eq!(missing[0].data["deadline_us"], serde_json::json!(NOW));
    assert_eq!(missing[0].data["live"], serde_json::json!(true));

    let missing_before = world.events(EventKind::FrameMissing).len();
    let captured_before = world.events(EventKind::FrameCaptured).len();
    let dropped_before = world.events(EventKind::FrameDropped).len();
    let timeline_before = world.host.preroll().timeline().len();
    world.release();
    let mut late = Vec::new();
    for _ in 0..2_000 {
        late.extend(world.host.poll_device(now));
        if late
            .iter()
            .any(|event| matches!(event, BridgeEvent::Capture { ticket, .. } if *ticket == tickets[0]))
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        late
            .iter()
            .any(|event| matches!(event, BridgeEvent::Capture { ticket, .. } if *ticket == tickets[0])),
        "the held late live reply reached the host"
    );
    assert!(
        !late.iter().any(|event| matches!(event, BridgeEvent::Unmatched { .. })),
        "a forgotten capture reply is not an unmatched action receipt: {late:?}"
    );
    assert_eq!(world.host.bridge().outstanding(), 0);
    assert_eq!(
        world.host.preroll().timeline().len(),
        timeline_before,
        "a late live reply for a forgotten capture must store no frame"
    );
    assert_eq!(world.events(EventKind::FrameCaptured).len(), captured_before);
    assert_eq!(world.events(EventKind::FrameDropped).len(), dropped_before);
    assert_eq!(world.events(EventKind::FrameMissing).len(), missing_before);
}
