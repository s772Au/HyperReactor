//! Formal capture-feed input blocks: HostConfig -> Host -> real recording-device
//! capture -> ModelRequest. An explicit `image`/`video` block with
//! `source=feed:<id>` binds that capture feed at its configured position, keeps
//! its capability negotiation and max_age, and is never appended a second time.
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{
        self, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage, DeviceRequest, Frame,
        ImageGeometry, Rect, ResponseBody, Ticket,
    },
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, Detail, FeedSpec, FeedWindow, LatestWindow, Protocol, RpmClass,
            SourceKind, TargetKind,
        },
        validate::validate,
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::{EventKind, ObsEvent},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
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

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const MS: u64 = 1_000;
const NOW: u64 = 10_000 * MS;
const DUE_MS: u64 = 11_000;
const DUE: u64 = DUE_MS * MS;
const STEP_US: u64 = 1_000;

// ---------------------------------------------------------------------------
// Real recording device with reported geometry and host-clock frame times
// ---------------------------------------------------------------------------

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

/// A recording device whose capture replies report the geometry the host asked
/// for and the host instant at which the request was sent. It is the same
/// faithful-device shape used by the hosted video fixtures, reduced to the one
/// capture path this test needs.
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

    fn captures(&self) -> usize {
        self.inner
            .requests()
            .iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
            .count()
    }

    fn rewrite(&self, reply: &mut CaptureReply, request: &CaptureRequest, at_us: u64) {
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
                // Hold the ticket map across send+insert (RecordingDevice answers
                // synchronously) so the pump thread can never observe the reply
                // before its request is registered.
                let mut pending = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

// ---------------------------------------------------------------------------
// Model transport with declared input capabilities
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CappedTransport {
    inner: ScriptedTransport,
    caps: ModelCapabilities,
}

impl ModelTransport for CappedTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.inner.stream_into(req, cancel, sink);
    }

    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(self.caps)
    }
}

// ---------------------------------------------------------------------------
// Formal configuration and hosted fixture
// ---------------------------------------------------------------------------

fn text_block(text: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..BlockSpec::default()
    }
}

fn feed_block(kind: BlockKind, id: u32) -> BlockSpec {
    BlockSpec {
        kind,
        source: Some(format!("feed:{id}")),
        ..BlockSpec::default()
    }
}

fn image_block(id: u32) -> BlockSpec {
    feed_block(BlockKind::Image, id)
}

fn video_block(id: u32) -> BlockSpec {
    feed_block(BlockKind::Video, id)
}

fn feed(id: u32) -> FeedSpec {
    FeedSpec {
        id,
        window: FeedWindow {
            preroll_ms: Some(200),
            fps: Some(10.0),
            ..FeedWindow::default()
        },
        formats: vec!["raw".to_owned()],
        ..FeedSpec::default()
    }
}

fn trigger_config(blocks: Vec<BlockSpec>, feeds: Vec<FeedSpec>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(DUE_MS);
    config.source.period_ms = Some(1_000);
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = blocks;
    config.input.tools.core = false;
    config.capture.feeds = feeds;
    config.schedule.max_inflight = Some(1);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.context.follow = false;
    config
}

/// The formal HostConfig document shape used by the hosted video fixtures.
fn document(config: &TriggerConfig) -> String {
    json!({
        "device": {"url": "page.html"},
        "model": {"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"},
        "triggers": [serde_json::to_value(config).expect("the trigger config is JSON")],
    })
    .to_string()
}

struct Fixture {
    host: Host,
    device: Arc<GeometryDevice>,
    transport: ScriptedTransport,
    clock: Arc<ManualClock>,
}

fn fixture(config: TriggerConfig, caps: ModelCapabilities) -> Fixture {
    fixture_in(config, caps, small_scene())
}

fn fixture_in(config: TriggerConfig, caps: ModelCapabilities, info: adapter::SceneInfo) -> Fixture {
    let mut host_config = HostConfig::from_json_str(&document(&config))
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
    assert_eq!(planned.len(), 1, "one resolved trigger");
    let slot = planned[0].slot;
    let config = (*planned[0].config).clone();
    let device = GeometryDevice::new(&info);
    let transport = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed {
        usage: None,
    })]);
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone() as Arc<dyn Device>);
    deps.model = Some(Arc::new(CappedTransport {
        inner: transport.clone(),
        caps,
    }));
    deps.clock = clock.clone();
    deps.output = Arc::new(RecordingOutput::new());
    let host = Host::new(host_config, deps);
    let mut fx = Fixture {
        host,
        device,
        transport,
        clock,
    };
    for _ in 0..2_000 {
        if fx.host.scene().observed {
            break;
        }
        fx.host.step(NOW);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(fx.host.scene().observed, "the host observed the scene");
    fx.host
        .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .expect("the Trigger registers");
    fx
}

impl Fixture {
    fn step(&mut self) {
        let now = self.clock.advance(STEP_US);
        self.host.step(now);
        thread::sleep(Duration::from_micros(300));
    }

    fn step_until(&mut self, until_us: u64) {
        while self.clock.now() < until_us {
            self.step();
        }
    }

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

    fn settle(&mut self, limit_ms: u64) -> bool {
        self.run_until(limit_ms, |f| {
            f.host.rounds().is_empty()
                && f.host.llm_rounds().is_empty()
                && !f.host.programs_busy()
        })
    }

    fn wait_prepared(&mut self, deadline_us: u64, wanted: usize, limit_ms: u64) -> bool {
        let until = deadline_us.saturating_add(limit_ms * MS);
        loop {
            let ready = self
                .host
                .preroll()
                .prepared()
                .iter()
                .filter(|block| block.deadline_us == deadline_us)
                .count();
            if ready >= wanted {
                return true;
            }
            if self.clock.now() >= until {
                return false;
            }
            self.step();
        }
    }

    fn fire_round(&mut self, deadline_us: u64, limit_ms: u64) -> bool {
        if self.clock.now() < deadline_us {
            self.step_until(deadline_us);
        }
        self.settle(limit_ms)
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.transport.requests()
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Request-content helpers (strip only the known trailing volatile clock)
// ---------------------------------------------------------------------------

fn stable_content(request: &ModelRequest) -> Vec<Value> {
    let mut content = request
        .input
        .iter()
        .rev()
        .find(|item| item["role"] == "user" && item["content"].is_array())
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default();
    while let Some(part) = content.last() {
        let volatile = part["type"] == "input_text"
            && part["text"].as_str().is_some_and(|text| {
                text.starts_with("[HR_CLOCK]")
                    || text.starts_with("[TG_AGING]")
                    || text.starts_with("[SYS_GRACE]")
            });
        if volatile {
            content.pop();
        } else {
            break;
        }
    }
    content
}

fn is_image_annotations(part: &Value) -> bool {
    part["type"] == "input_text"
        && part["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Image annotations for the preceding image"))
}

fn summaries(request: &ModelRequest) -> Vec<String> {
    stable_content(request)
        .iter()
        .filter(|part| !is_image_annotations(part))
        .map(|part| match part["type"].as_str() {
            Some("input_image") => "<image>".to_owned(),
            Some("input_text") => part["text"].as_str().unwrap_or_default().to_owned(),
            other => format!("<{}>", other.unwrap_or("?")),
        })
        .collect()
}

fn images(request: &ModelRequest) -> Vec<String> {
    stable_content(request)
        .iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

fn texts(request: &ModelRequest) -> Vec<String> {
    stable_content(request)
        .iter()
        .filter(|part| part["type"] == "input_text" && !is_image_annotations(part))
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

// ---------------------------------------------------------------------------
// Acceptance tests
// ---------------------------------------------------------------------------

#[test]
fn edge_capture_stays_in_the_viewport_and_reaches_the_model() {
    use hyperreactor_kernel::contract::config::{Roi, Scale};

    for scale in [Scale::Device, Scale::Css] {
        let mut info = small_scene();
        info.viewport.dpr = 2.0;
        let mut view = feed(1);
        view.scale = scale;
        // The covered area ends at device pixel (128, 96). Rounding the
        // origin and size separately would ask for (65, 49) in CSS pixels.
        view.roi = Some(Roi {
            x: 1,
            y: 1,
            w: 127,
            h: 95,
        });
        let mut fx = fixture_in(
            trigger_config(vec![text_block("look"), image_block(1)], vec![view]),
            ModelCapabilities::all(),
            info,
        );
        let prepared = fx.wait_prepared(DUE, 1, 1_000);
        assert!(fx.device.captures() > 0);
        for (_, request, _) in fx.device.inner.requests() {
            if let DeviceRequest::Capture(capture) = request {
                assert_eq!(
                    capture.roi,
                    Some(Rect {
                        x: 1,
                        y: 1,
                        width: 63,
                        height: 47
                    })
                );
            }
        }
        assert!(prepared, "the edge capture must survive block preparation");
        assert!(fx.fire_round(DUE, 1_500));
        let requests = fx.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(images(&requests[0]).len(), 1);
        assert!(fx.events(EventKind::FrameMissing).is_empty());
    }
}

#[test]
fn prepared_edge_capture_outlives_the_original_frame_report() {
    use hyperreactor_kernel::{contract::config, host::preroll::BlockRequest, roi::Roi};

    let mut info = small_scene();
    info.viewport.dpr = 2.0;
    let mut view = feed(1);
    view.scale = config::Scale::Device;
    view.roi = Some(config::Roi {
        x: 1,
        y: 1,
        w: 127,
        h: 95,
    });
    let mut fx = fixture_in(
        trigger_config(vec![image_block(1)], vec![view]),
        ModelCapabilities::all(),
        info,
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    let mut pre = std::mem::take(fx.host.preroll_mut());
    let block = &pre.prepared()[0];
    let first = block.frames[0];
    let request = BlockRequest {
        trigger: block.trigger,
        version: block.version,
        deadline_us: DUE,
        feed_id: block.feed_id.clone(),
        geometry: Roi::new(1, 1, 127, 95),
        allow_unknown_geometry: false,
    };
    // The first frame predates the deadline. Expire its pixels and report
    // while the encoded block is still within its deadline-based retention.
    assert!(pre.frame_geometry(first).is_some());
    let now = DUE + pre.timeline().retention_us();
    fx.clock.set(now);
    pre.poll(&mut fx.host, now);
    assert!(pre.frame_geometry(first).is_none());
    assert_eq!(pre.prepared().len(), 1);
    let taken = pre.take(fx.host.kernel(), &request, now, fx.host.bus());
    assert!(
        taken.is_some(),
        "timeline eviction changed the prepared geometry"
    );
}

#[test]
fn explicit_image_block_reaches_real_capture_in_its_configured_position() {
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![feed(1)]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.device.captures() > 0, "the recording device performed a real capture");
    assert!(fx.fire_round(DUE, 1_500), "the scheduled round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    let request = &requests[0];
    assert_eq!(
        summaries(request),
        vec!["look".to_owned(), "<image>".to_owned()],
        "the image stays in the configured block position: {:?}",
        stable_content(request)
    );
    let text = texts(request).join(" | ");
    assert!(
        !text.contains("no frame in the requested window"),
        "the explicit block must not degrade to a missing-frame note: {text}"
    );
    assert!(
        fx.events(EventKind::FrameMissing).is_empty(),
        "a fresh capture emits no frame.missing: {:?}",
        fx.events(EventKind::FrameMissing)
    );
    let frames = images(request);
    assert_eq!(frames.len(), 1, "the referenced feed is not appended twice");
    assert!(!frames[0].is_empty(), "the frame is an encoded image URL");
}

#[test]
fn capture_only_config_still_appends_each_feed_in_order() {
    let mut fx = fixture(
        trigger_config(vec![text_block("look")], vec![feed(1), feed(2)]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 2, 1_200), "both capture feeds prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the scheduled round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned(), "<image>".to_owned()],
        "capture-only feeds keep their declaration order after the configured blocks"
    );
    assert_eq!(images(&requests[0]).len(), 2, "each unreferenced feed contributes one block");
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = assembled
        .last()
        .and_then(|event| event.data["media"].as_array().cloned())
        .unwrap_or_default();
    let ids: Vec<u64> = media.iter().filter_map(|report| report["feed"].as_u64()).collect();
    assert_eq!(ids, vec![1, 2], "the two media reports keep the feed order: {media:?}");
    assert!(fx.events(EventKind::FrameMissing).is_empty(), "no feed is missing");
}

#[test]
fn explicit_reference_is_not_duplicated_and_unreferenced_feed_is_appended() {
    let mut fx = fixture(
        trigger_config(
            vec![text_block("look"), image_block(1)],
            vec![feed(1), feed(2)],
        ),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 2, 1_200), "both capture feeds prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the scheduled round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned(), "<image>".to_owned()],
        "feed 1 stays at the block position and only unreferenced feed 2 is appended"
    );
    assert_eq!(images(&requests[0]).len(), 2, "feed 1 is not appended a second time");
    assert!(fx.events(EventKind::FrameMissing).is_empty(), "no feed is missing");
}

#[test]
fn same_kind_multiple_references_keep_positions_and_share_one_capture_frame() {
    let mut fx = fixture(
        trigger_config(
            vec![text_block("look"), image_block(1), image_block(1)],
            vec![feed(1)],
        ),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the scheduled round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned(), "<image>".to_owned()],
        "both configured image blocks keep their positions"
    );
    let frames = images(&requests[0]);
    assert_eq!(frames.len(), 2, "each explicit block renders the shared capture sample");
    assert_eq!(frames[0], frames[1], "the two blocks share the one prepared capture frame");
    assert!(fx.events(EventKind::FrameMissing).is_empty(), "no feed is missing");
    let assembled = fx.events(EventKind::RoundAssembled);
    let media = assembled
        .last()
        .and_then(|event| event.data["media"].as_array().cloned())
        .unwrap_or_default();
    assert_eq!(media.len(), 1, "one capture feed is sampled once: {media:?}");
}

#[test]
fn mixed_image_video_references_are_refused_by_validate_and_formal_resolve() {
    let mixed = trigger_config(
        vec![text_block("look"), image_block(1), video_block(1)],
        vec![feed(1)],
    );
    let violations = validate(&mixed).expect_err("mixed kinds on one capture feed are refused");
    let paths: Vec<&str> = violations
        .iter()
        .filter(|violation| violation.rule == "input.blocks.kind.conflict")
        .map(|violation| violation.path.as_str())
        .collect();
    assert_eq!(
        paths,
        vec!["input.blocks[1].kind", "input.blocks[2].kind"],
        "every enabled conflicting block is named once: {violations:?}"
    );
    assert!(
        violations.iter().all(|violation| violation.message.contains("capture feed 1")),
        "the violation names the capture feed: {violations:?}"
    );

    // Same-kind multiple references, different feeds, and disabled blocks stay
    // valid: only enabled mixed-kind references to one capture feed fail closed.
    assert!(validate(&trigger_config(
        vec![text_block("look"), image_block(1), image_block(1)],
        vec![feed(1)],
    ))
    .is_ok(), "same-kind image references remain valid");
    assert!(validate(&trigger_config(
        vec![text_block("look"), video_block(1), video_block(1)],
        vec![feed(1)],
    ))
    .is_ok(), "same-kind video references remain valid");
    assert!(validate(&trigger_config(
        vec![text_block("look"), image_block(1), video_block(2)],
        vec![feed(1), feed(2)],
    ))
    .is_ok(), "different capture feeds may use different kinds");
    let mut disabled_video = video_block(1);
    disabled_video.enabled = false;
    assert!(validate(&trigger_config(
        vec![text_block("look"), image_block(1), disabled_video],
        vec![feed(1)],
    ))
    .is_ok(), "a disabled block declares no kind conflict");

    // The formal HostConfig path reports the same failure at the block kind.
    let errors = HostConfig::from_json_str(&document(&mixed))
        .expect("the mixed document parses")
        .resolve(NOW)
        .expect_err("the formal resolve refuses mixed kinds");
    for path in [
        "triggers[0].input.blocks[1].kind",
        "triggers[0].input.blocks[2].kind",
    ] {
        assert!(
            errors.iter().any(|error| error.path == path
                && error.message.contains("input.blocks.kind.conflict")),
            "the formal error names {path}: {errors:?}"
        );
    }
}

#[test]
fn explicit_video_block_is_negotiated_as_video_and_gets_real_capture_frames() {
    let video_only = ModelCapabilities {
        text: true,
        image: false,
        video: true,
        audio: false,
    };
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), video_block(1)], vec![feed(1)]),
        video_only,
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the video-only round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "the video-only route sends the request");
    let request = &requests[0];
    let frames = images(request);
    assert!(!frames.is_empty(), "the real capture frames reach the video-only route");
    let summaries = summaries(request);
    let announcement = format!("[host] video block 1: {} pre-rolled frame(s)", frames.len());
    assert_eq!(
        summaries.first().map(String::as_str),
        Some("look"),
        "the text block stays first: {summaries:?}"
    );
    assert_eq!(
        summaries.get(1).map(String::as_str),
        Some(announcement.as_str()),
        "the video announcement names the configuration-visible feed id: {summaries:?}"
    );
    assert_eq!(summaries.len(), 2 + frames.len(), "frames follow the announcement: {summaries:?}");
    assert!(
        summaries[2..].iter().all(|summary| summary == "<image>"),
        "only the captured frames follow the announcement: {summaries:?}"
    );
    let text = texts(request).join(" | ");
    assert!(!text.contains("is not supported"), "no image fallback or unsupported note: {text}");
    assert!(
        !text.contains("no frame in the requested window"),
        "a fresh video capture has no missing-frame note: {text}"
    );
    assert!(fx.events(EventKind::FrameMissing).is_empty(), "no feed is missing");
}

#[test]
fn explicit_video_block_on_image_only_route_is_omitted_as_video() {
    let image_only = ModelCapabilities {
        text: true,
        image: true,
        video: false,
        audio: false,
    };
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), video_block(1)], vec![feed(1)]),
        image_only,
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the image-only round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "the text block keeps this round observable");
    let request = &requests[0];
    assert!(
        images(request).is_empty(),
        "an image-only route must not receive the video capture as an image: {:?}",
        summaries(request)
    );
    let summaries = summaries(request);
    assert_eq!(summaries.len(), 2, "look plus one omitted-video note: {summaries:?}");
    assert_eq!(summaries[0], "look");
    assert!(
        summaries[1].starts_with("[host] block 1: video is not supported by route "),
        "the note names the video modality at the configuration feed id: {summaries:?}"
    );
    assert!(summaries[1].ends_with("; omitted"), "{summaries:?}");
    let text = texts(request).join(" | ");
    assert!(
        !text.contains("image is not supported"),
        "the capture is classified by its video block, not as an image: {text}"
    );
    let assembled = fx.events(EventKind::RoundAssembled);
    let degraded = assembled
        .last()
        .map(|event| event.data["degraded"].clone())
        .unwrap_or(Value::Null);
    let reasons = degraded.as_array().cloned().unwrap_or_default();
    assert!(
        reasons.iter().any(|reason| reason.as_str().is_some_and(|text| text.contains("video"))),
        "the omission is reported as a video degradation: {reasons:?}"
    );
    assert!(fx.events(EventKind::RoundAborted).is_empty(), "omit policy does not abort");
}

#[test]
fn explicit_video_block_on_image_only_route_rejects_when_configured() {
    let image_only = ModelCapabilities {
        text: true,
        image: true,
        video: false,
        audio: false,
    };
    let mut reject = video_block(1);
    reject
        .params
        .insert("on_unsupported".to_owned(), json!("reject"));
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), reject], vec![feed(1)]),
        image_only,
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the aborted round settles");
    assert!(
        fx.requests().is_empty(),
        "the reject policy prevents the model request"
    );
    let aborted = fx.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the round aborts once: {aborted:?}");
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("UnsupportedModality")
            && reason.contains("block 1")
            && reason.contains("video"),
        "the reject reason names UnsupportedModality, block 1 and video: {reason}"
    );
}

#[test]
fn explicit_capture_feed_honours_block_max_age_for_fresh_and_stale_frames() {
    // Fresh bound: the delivered frame is within max_age_ms and stays in the block.
    let mut fresh_image = image_block(1);
    fresh_image.max_age_ms = Some(10_000);
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), fresh_image], vec![feed(1)]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the fresh round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "the fresh round sends one request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned()],
        "a fresh explicit capture stays at its block position"
    );
    assert_eq!(images(&requests[0]).len(), 1, "the fresh frame is sent once");
    assert!(fx.events(EventKind::FrameMissing).is_empty(), "the fresh frame is not missing");

    // Stale bound: the same real capture is older than max_age_ms and is treated
    // as missing in place; the text block keeps the round observable.
    let mut stale_image = image_block(1);
    stale_image.max_age_ms = Some(1);
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), stale_image], vec![feed(1)]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000), "the capture feed prepared a block");
    assert!(fx.fire_round(DUE, 1_500), "the stale round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "the text block keeps the stale round observable");
    assert_eq!(
        summaries(&requests[0]),
        vec![
            "look".to_owned(),
            "[host] feed 1: no frame in the requested window".to_owned(),
        ],
        "the stale capture is replaced at its block position, not sent: {:?}",
        stable_content(&requests[0])
    );
    assert!(
        images(&requests[0]).is_empty(),
        "no frame older than input.blocks[*].max_age_ms may be sent"
    );
    assert!(
        fx.events(EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["feed"] == json!(1)),
        "the stale capture is reported as feed 1 missing: {:?}",
        fx.events(EventKind::FrameMissing)
    );
}

// ---------------------------------------------------------------------------
// Window, per-feed budget, quality/detail and token-budget boundaries
// ---------------------------------------------------------------------------

fn media_report(fx: &Fixture) -> Value {
    fx.events(EventKind::RoundAssembled)
        .last()
        .and_then(|event| event.data["media"].as_array())
        .and_then(|media| media.first())
        .cloned()
        .expect("one round.assembled media report")
}

fn frame_offsets(report: &Value) -> Vec<i64> {
    report["frame_offsets_us"]
        .as_array()
        .expect("frame_offsets_us array")
        .iter()
        .map(|value| value.as_i64().expect("signed offset"))
        .collect()
}

#[test]
fn feed_max_frames_and_max_bytes_truncate_the_selected_window_and_report_the_budget() {
    // Zero is not a wildcard for either per-feed limit: validation refuses it.
    let mut zero = feed(1);
    zero.max_bytes = 0;
    let violations = validate(&trigger_config(
        vec![text_block("look"), image_block(1)],
        vec![zero],
    ))
    .expect_err("max_bytes=0 is refused by contract validation");
    assert!(
        violations.iter().any(|violation| {
            violation.rule == "capture.feeds.max_bytes.positive"
                && violation.path == "capture.feeds[0].max_bytes"
        }),
        "the violation names the byte bound: {violations:?}"
    );

    // 200ms at 10fps plans three instants. max_frames=1 keeps the newest one
    // and reports the two dropped oldest instants as budget truncation.
    let mut by_frames = feed(1);
    by_frames.max_frames = 1;
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![by_frames]),
        ModelCapabilities::all(),
    );
    assert!(
        fx.wait_prepared(DUE, 1, 1_000),
        "the frame-limited capture prepared a block"
    );
    assert!(fx.fire_round(DUE, 1_500), "the frame-limited round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned()],
        "the image block stays at its configured position"
    );
    let report = media_report(&fx);
    assert_eq!(report["feed"], json!(1));
    assert_eq!(report["window"], json!("preroll_ms"));
    assert_eq!(
        report["filled"],
        json!(1),
        "one newest instant was kept: {report}"
    );
    assert_eq!(report["unique"], json!(1), "{report}");
    assert_eq!(
        report["missing"],
        json!(2),
        "two oldest instants were dropped: {report}"
    );
    assert_eq!(report["truncated"], json!(true), "{report}");
    assert_eq!(report["complete"], json!(false), "{report}");
    let kept = frame_offsets(&report);
    assert_eq!(kept.len(), 1, "{report}");
    assert!(
        (-90_000..=-10_000).contains(&kept[0]),
        "the kept frame is the newest instant, half a period early: {kept:?}"
    );
    let selected = fx.events(EventKind::FrameSelected);
    assert!(
        selected.iter().any(|event| {
            event.data["feed"] == json!("1")
                && event.data["filled"] == json!(1)
                && event.data["truncated"] == json!(true)
        }),
        "the selection itself reports truncation: {selected:?}"
    );
    assert!(
        fx.events(EventKind::FrameMissing).iter().any(|event| {
            event.data["feed"] == json!(1)
                && event.data["count"] == json!(2)
                && event.data["truncated"] == json!(true)
        }),
        "the delivered block reports the budget truncation: {:?}",
        fx.events(EventKind::FrameMissing)
    );

    // A frame limit equal to the planned window keeps every instant complete.
    let mut exact = feed(1);
    exact.max_frames = 3;
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![exact]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    assert!(fx.fire_round(DUE, 1_500));
    let report = media_report(&fx);
    assert_eq!(report["planned"], json!(3));
    assert_eq!(report["filled"], json!(3));
    assert_eq!(report["unique"], json!(3));
    assert_eq!(report["missing"], json!(0));
    assert_eq!(report["truncated"], json!(false));
    assert_eq!(report["complete"], json!(true), "{report}");
    let kept = frame_offsets(&report);
    assert_eq!(kept.len(), 3, "{report}");
    for pair in kept.windows(2) {
        let gap = (pair[1] - pair[0]).unsigned_abs();
        assert!(
            (60_000..=140_000).contains(&gap),
            "consecutive instants are about 100ms apart: {kept:?}"
        );
    }
    assert!(
        fx.events(EventKind::FrameMissing).is_empty(),
        "an exact window reports nothing missing"
    );

    // max_bytes counts stored pixel bytes: each 64x48 RGBA frame is 12288
    // bytes, so 2 * 12288 keeps the two newest frames and drops the oldest.
    let mut by_bytes = feed(1);
    by_bytes.max_bytes = 2 * 64 * 48 * 4;
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![by_bytes]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    assert!(fx.fire_round(DUE, 1_500));
    let requests = fx.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        images(&requests[0]).len(),
        1,
        "the prepared block still delivers one image"
    );
    let report = media_report(&fx);
    assert_eq!(
        report["filled"],
        json!(2),
        "two newest frames fit the limit: {report}"
    );
    assert_eq!(report["unique"], json!(2), "{report}");
    assert_eq!(report["missing"], json!(1), "{report}");
    assert_eq!(report["truncated"], json!(true), "{report}");
    assert_eq!(report["complete"], json!(false), "{report}");
    let kept = frame_offsets(&report);
    assert_eq!(kept.len(), 2, "{report}");
    let gap = (kept[1] - kept[0]).unsigned_abs();
    assert!(
        (60_000..=140_000).contains(&gap),
        "the two kept frames are consecutive instants: {kept:?}"
    );
    assert!(
        (-90_000..=-10_000).contains(&kept[1]),
        "the newest frame is kept: {kept:?}"
    );
}

#[test]
fn feed_quality_and_detail_reach_the_prepared_block_and_the_request() {
    let mut low = feed(1);
    low.quality = 20;
    low.detail = Detail::Low;
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![low]),
        ModelCapabilities::all(),
    );
    assert!(
        fx.wait_prepared(DUE, 1, 1_000),
        "the low-detail feed prepared"
    );
    let quality = fx
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.deadline_us == DUE)
        .map(|block| block.quality);
    assert_eq!(
        quality,
        Some(20),
        "the declared feed quality reaches the prepared snapshot"
    );
    assert!(fx.fire_round(DUE, 1_500), "the low-detail round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1);
    let image = stable_content(&requests[0])
        .into_iter()
        .find(|part| part["type"] == "input_image")
        .expect("the request carries the captured image");
    assert_eq!(
        image["detail"],
        json!("low"),
        "the declared feed detail reaches the request image: {image}"
    );

    // The default feed keeps quality 90 and exposes detail high.
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![feed(1)]),
        ModelCapabilities::all(),
    );
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    let quality = fx
        .host
        .preroll()
        .prepared()
        .iter()
        .find(|block| block.deadline_us == DUE)
        .map(|block| block.quality);
    assert_eq!(quality, Some(90), "the default feed quality is 90");
    assert!(fx.fire_round(DUE, 1_500));
    let requests = fx.requests();
    assert_eq!(requests.len(), 1);
    let image = stable_content(&requests[0])
        .into_iter()
        .find(|part| part["type"] == "input_image")
        .expect("the default request carries the captured image");
    assert_eq!(
        image["detail"],
        json!("high"),
        "the default feed detail is high: {image}"
    );
}

#[test]
fn latest_window_samples_the_live_timeline_into_the_next_request() {
    let mut live = feed(1);
    live.window = FeedWindow {
        latest: Some(LatestWindow {
            count: 2,
            max_age_ms: 600,
        }),
        ..FeedWindow::default()
    };
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![live]),
        ModelCapabilities::all(),
    );
    assert!(fx.fire_round(DUE, 1_500), "the latest-window round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned()],
        "the live latest sample stays at the configured block position"
    );
    assert_eq!(images(&requests[0]).len(), 1);
    let report = media_report(&fx);
    assert_eq!(report["feed"], json!(1));
    assert_eq!(report["window"], json!("latest"));
    assert_eq!(
        report["planned"],
        json!(2),
        "latest count=2 asks for two slots: {report}"
    );
    assert_eq!(report["filled"], json!(2), "{report}");
    assert_eq!(report["unique"], json!(2), "{report}");
    assert_eq!(report["missing"], json!(0), "{report}");
    assert_eq!(report["truncated"], json!(false), "{report}");
    assert_eq!(report["complete"], json!(true), "{report}");
    let offsets = frame_offsets(&report);
    assert_eq!(offsets.len(), 2, "{report}");
    let gap = (offsets[1] - offsets[0]).unsigned_abs();
    assert!(
        (5_000..=25_000).contains(&gap),
        "latest samples about 10ms apart on the 100Hz live stream: {offsets:?}"
    );
    assert!(
        (-30_000..=0).contains(&offsets[1]),
        "the newest live frame was captured at or just before the round: {offsets:?}"
    );
    let selected = fx.events(EventKind::FrameSelected);
    assert!(
        selected.iter().any(|event| {
            event.data["feed"] == json!("1")
                && event.data["planned"] == json!(2)
                && event.data["filled"] == json!(2)
                && event.data["complete"] == json!(true)
                && event.data["truncated"] == json!(false)
                && event.data["host_encoded"] == json!(true)
        }),
        "the live host encode reports a complete latest sample: {selected:?}"
    );
    assert!(
        fx.events(EventKind::FrameMissing).is_empty(),
        "a fully sampled latest window reports nothing missing"
    );
}

#[test]
fn range_window_live_sampling_delivers_the_configured_grid() {
    let mut live = feed(1);
    live.window = FeedWindow {
        range_ms: Some([-500, -100]),
        fps: Some(10.0),
        ..FeedWindow::default()
    };
    let mut fx = fixture(
        trigger_config(vec![text_block("look"), image_block(1)], vec![live]),
        ModelCapabilities::all(),
    );
    assert!(fx.fire_round(DUE, 1_500), "the range-window round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1, "one model request");
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned()],
        "the range sample stays at the configured block position"
    );
    assert_eq!(images(&requests[0]).len(), 1);
    let report = media_report(&fx);
    assert_eq!(report["feed"], json!(1));
    assert_eq!(report["window"], json!("range_ms"));
    assert_eq!(
        report["planned"],
        json!(5),
        "500ms at 10fps ending at -100ms: {report}"
    );
    assert_eq!(report["filled"], json!(5), "{report}");
    assert_eq!(report["unique"], json!(5), "{report}");
    assert_eq!(report["missing"], json!(0), "{report}");
    assert_eq!(report["truncated"], json!(false), "{report}");
    assert_eq!(report["complete"], json!(true), "{report}");
    let offsets = frame_offsets(&report);
    assert_eq!(offsets.len(), 5, "{report}");
    for pair in offsets.windows(2) {
        let gap = (pair[1] - pair[0]).unsigned_abs();
        assert!(
            (60_000..=140_000).contains(&gap),
            "grid instants are about 100ms apart: {offsets:?}"
        );
    }
    assert!(
        (-540_000..=-460_000).contains(&offsets[0]),
        "the oldest sample is about 500ms before the anchor: {offsets:?}"
    );
    assert!(
        (-140_000..=-60_000).contains(&offsets[4]),
        "the newest sample is about 100ms before the anchor: {offsets:?}"
    );
}

#[test]
fn capture_budget_max_tokens_drops_images_and_reports_the_degradation() {
    let mut tight = trigger_config(vec![text_block("look"), image_block(1)], vec![feed(1)]);
    tight.capture.budget.max_tokens = Some(1);
    let mut fx = fixture(tight, ModelCapabilities::all());
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    assert!(fx.fire_round(DUE, 1_500), "the token-limited round settles");
    let requests = fx.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned()],
        "one visual token cannot pay for the image: {:?}",
        stable_content(&requests[0])
    );
    assert!(images(&requests[0]).is_empty());
    let assembled = fx.events(EventKind::RoundAssembled);
    let event = assembled.last().expect("the round emitted round.assembled");
    let reasons = event.data["degraded"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        reasons.iter().any(|reason| reason.as_str()
            == Some("the capture budget dropped 1 oldest unpinned image(s)")),
        "the visual token bound is reported as an image budget drop: {reasons:?}"
    );
    let report = media_report(&fx);
    assert_eq!(
        report["complete"],
        json!(true),
        "the prepared capture itself is complete before the image budget: {report}"
    );
    assert_eq!(report["unique"], json!(3));

    // A generous token bound keeps the same image.
    let mut loose = trigger_config(vec![text_block("look"), image_block(1)], vec![feed(1)]);
    loose.capture.budget.max_tokens = Some(u32::MAX);
    let mut fx = fixture(loose, ModelCapabilities::all());
    assert!(fx.wait_prepared(DUE, 1, 1_000));
    assert!(fx.fire_round(DUE, 1_500));
    let requests = fx.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        summaries(&requests[0]),
        vec!["look".to_owned(), "<image>".to_owned()],
        "the generous token bound keeps the image"
    );
    let assembled = fx.events(EventKind::RoundAssembled);
    let event = assembled.last().expect("the round emitted round.assembled");
    let degraded = event.data["degraded"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        degraded.is_empty(),
        "the generous bound degrades nothing: {degraded:?}"
    );
}
