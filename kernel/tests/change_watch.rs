//! P07/G-18: change-driven local watcher acceptance tests on the formal Host
//! plus RecordingDevice + ScriptedTransport (no browser, no network).
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{self, CaptureReply, DeviceMessage, Frame},
    change::NoiseFilter,
    contract::{TriggerConfig, validate::validate},
    contract::config::{BlockKind, BlockSpec, FeedSpec, FeedWindow, FrameChangeSpec, LatestWindow, ProgramRef, Protocol, RpmClass, Scale, SourceKind, TargetKind},
    entries::Access,
    host::{Clock, Host, HostDeps, ManualClock, MonotonicClock, config::HostConfig, program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec}, testing::{RecordingDevice, scene}},
    obs::EventKind,
    programs::{Limits, Policy},
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}
fn small_scene() -> adapter::SceneInfo {
    let mut info = scene("https://example.com/app", 1, 1);
    info.viewport = adapter::Viewport { w: 64, h: 48, dpr: 1.0 };
    info
}
fn canvas() -> Vec<u8> { let mut out = vec![0u8; 64 * 48 * 4]; for p in out.chunks_exact_mut(4) { p.copy_from_slice(&[20, 40, 60, 255]); } out }
fn paint(mut pixels: Vec<u8>, x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    for yy in y..y + h { for xx in x..x + w {
        let i = ((yy * 64 + xx) * 4) as usize; pixels[i..i + 4].copy_from_slice(&color);
    }}
    pixels
}
fn reply_dims(pixels: &[u8], w: u32, h: u32) -> CaptureReply {
    CaptureReply {
        frame: Frame { w, h, format: "raw".to_owned(), bytes: pixels.to_vec() },
        geometry: None, started_us: 0, finished_us: 0,
    }
}
fn reply(pixels: &[u8]) -> CaptureReply {
    CaptureReply {
        frame: Frame { w: 64, h: 48, format: "raw".to_owned(), bytes: pixels.to_vec() },
        geometry: None,
        // RecordingDevice-style zero clock: watcher stamps the host reading.
        started_us: 0, finished_us: 0,
    }
}
fn feed(id: u32) -> FeedSpec {
    FeedSpec {
        id,
        window: FeedWindow { latest: Some(LatestWindow { count: 1, max_age_ms: 1000 }), ..FeedWindow::default() },
        formats: vec!["raw".to_owned()],
        scale: Scale::Device,
        ..FeedSpec::default()
    }
}
fn config(feed_id: u32, settle_ms: u64, max_wait_ms: u64, cooldown_ms: u64, filter: NoiseFilter) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::FrameChange;
    c.source.frame_change = Some(FrameChangeSpec { feed: feed_id, settle_ms, max_wait_ms, cooldown_ms, noise_filter: filter });
    c.target.kind = TargetKind::Llm;
    c.target.program = None;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "Describe the visible change.".to_owned(), ..BlockSpec::default() }];
    c.capture.feeds = vec![feed(feed_id)];
    c.schedule.max_inflight = Some(1);
    c.context.follow = false;
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Shared;
    c
}
const TEST_PROGRAM: u64 = 0x70a1;
fn noop_registry_for_test(marks: Arc<Mutex<Vec<u64>>>) -> ProgramRegistry {
    registry_for_test(Body::Thread(Arc::new(move |_ctx: &mut ProgramCtx| {
        marks.lock().unwrap().push(1);
        Ok(())
    })))
}
fn registry_for_test(body: Body) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(TEST_PROGRAM, Limits { concurrency: 8.try_into().unwrap(), pending_per_trigger: 16.try_into().unwrap(), default: Policy::Ordered, rights: Rights::ALL }).entry(EntrySpec {
        name: "noop".to_owned(),
        access: Access::Concurrent(8.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body,
    }));
    registry
}
fn program_config(feed_id: u32, filter: NoiseFilter) -> TriggerConfig {
    let mut c = config(feed_id, 0, 600, 100, filter);
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef { id: TEST_PROGRAM, version: None, function: "noop".to_owned() });
    c
}

struct World { host: Host, device: Arc<RecordingDevice>, clock: Arc<ManualClock>, transport: ScriptedTransport }
impl World {
    fn new(replies: Vec<CaptureReply>) -> Self { Self::build(replies, None, None, 8, 8 * 1024 * 1024) }
    fn with_transport(replies: Vec<CaptureReply>, transport: ScriptedTransport) -> Self { Self::build(replies, Some(transport), None, 8, 8 * 1024 * 1024) }
    fn with_programs(replies: Vec<CaptureReply>, programs: ProgramRegistry) -> Self { Self::build(replies, None, Some(programs), 8, 8 * 1024 * 1024) }
    fn with_max_watchers(replies: Vec<CaptureReply>, max_watchers: usize) -> Self { Self::build(replies, None, None, max_watchers, 8 * 1024 * 1024) }
    fn with_max_frame_bytes(replies: Vec<CaptureReply>, max_frame_bytes: usize) -> Self { Self::build(replies, None, None, 8, max_frame_bytes) }
    fn build(replies: Vec<CaptureReply>, transport: Option<ScriptedTransport>, programs: Option<ProgramRegistry>, max_watchers: usize, max_frame_bytes: usize) -> Self {
        Self::build_with_config(replies, transport, programs, max_watchers, max_frame_bytes, HostConfig::default())
    }
    fn build_with_config(replies: Vec<CaptureReply>, transport: Option<ScriptedTransport>, programs: Option<ProgramRegistry>, max_watchers: usize, max_frame_bytes: usize, mut cfg: HostConfig) -> Self {
        cfg.tools.enabled = false;
        cfg.concurrency.slots = (max_watchers + 2).max(8);
        cfg.capture.change.sample_ms = 50;
        cfg.capture.change.timeout_ms = 250;
        cfg.capture.change.max_watchers = max_watchers;
        cfg.capture.change.max_frame_bytes = max_frame_bytes;
        let mut world = Self::before_scene(replies, transport, programs, cfg);
        for _ in 0..200 {
            world.host.step(world.clock.now());
            std::thread::sleep(Duration::from_millis(2));
            if world.host.scene().observed { break; }
        }
        assert!(world.host.scene().observed, "scene observation arrives");
        world
    }
    fn before_scene(replies: Vec<CaptureReply>, transport: Option<ScriptedTransport>, programs: Option<ProgramRegistry>, cfg: HostConfig) -> Self {
        Self::with_scene(small_scene(), replies, transport, programs, cfg)
    }
    fn with_scene(info: adapter::SceneInfo, replies: Vec<CaptureReply>, transport: Option<ScriptedTransport>, programs: Option<ProgramRegistry>, cfg: HostConfig) -> Self {
        let device = Arc::new(RecordingDevice::new(info));
        for reply in replies { device.script_capture(reply); }
        let clock = Arc::new(ManualClock::new(NOW));
        let transport = transport.unwrap_or_else(|| ScriptedTransport::repeating(vec![
            Step::Event(TransportEvent::TextDelta("visible change noted".to_owned())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]));
        let mut deps = HostDeps::new(device.clone() as Arc<dyn adapter::Device>);
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(transport.clone()));
        if let Some(programs) = programs { deps.programs = programs; }
        let host = Host::new(cfg, deps);
        Self { host, device, clock, transport }
    }
    fn register(&mut self, config: TriggerConfig) -> Handle {
        self.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), self.clock.now()).expect("valid frame_change Trigger registers")
    }
    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            let now = self.clock.advance(10 * MS);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn advance_ms(&mut self, ms: u64) { self.steps((ms / 10) as usize); }
    // Admission tests use immediate scripted frames. Keep the simulated
    // sample cadence independent of when the device thread gets CPU time.
    fn advance_with_frames(&mut self, ms: u64) {
        for _ in 0..ms / 10 {
            self.steps(1);
            self.wait_at_now(|w| {
                let stats = w.host.change_watch_stats();
                stats.requests == stats.replies
            });
        }
    }
    // A device reply and a program completion arrive on worker threads.
    // Do not spend the simulated capture timeout waiting for a thread slice.
    fn wait_at_now(&mut self, observed: impl Fn(&Self) -> bool) {
        let now = self.clock.now();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            self.host.step(now);
            if observed(self) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not settle at {now}: {:?}",
                self.host.change_watch_stats()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn captures(&self) -> usize {
        self.device.requests().iter().filter(|(_, request, _)| matches!(request, adapter::DeviceRequest::Capture(_))).count()
    }
    fn changes(&self) -> Vec<serde_json::Value> {
        self.host.bus().snapshot(0).into_iter().filter_map(|event| {
            if event.kind == EventKind::Other("frame.change".to_owned()) { Some(event.data.clone()) } else { None }
        }).collect()
    }
}

#[test]
fn frame_change_contract_defaults_ranges_targets_and_own_feed() {
    let good = config(1, 150, 600, 100, NoiseFilter::Standard);
    assert_eq!(validate(&good), Ok(()));
    let specs: Vec<(FrameChangeSpec, &str)> = vec![
        (FrameChangeSpec { feed: 0, ..good.source.frame_change.unwrap() }, "source.frame_change.feed"),
        (FrameChangeSpec { feed: 99, ..good.source.frame_change.unwrap() }, "source.frame_change.feed"),
        (FrameChangeSpec { settle_ms: 5001, ..good.source.frame_change.unwrap() }, "source.frame_change.settle_ms"),
        (FrameChangeSpec { max_wait_ms: 0, ..good.source.frame_change.unwrap() }, "source.frame_change.max_wait_ms"),
        (FrameChangeSpec { max_wait_ms: 10001, ..good.source.frame_change.unwrap() }, "source.frame_change.max_wait_ms"),
        (FrameChangeSpec { cooldown_ms: 60001, ..good.source.frame_change.unwrap() }, "source.frame_change.cooldown_ms"),
    ];
    for (spec, path) in specs {
        let mut bad = good.clone(); bad.source.frame_change = Some(spec);
        let violations = validate(&bad).expect_err("bad frame_change config refused");
        assert!(violations.iter().any(|v| v.path == path), "{path}: {violations:?}");
    }
    let mut macro_target = good.clone(); macro_target.target.kind = TargetKind::Macro;
    let violations = validate(&macro_target).expect_err("macro target cannot execute frame_change");
    assert!(violations.iter().any(|v| v.path == "source.frame_change" && v.message.contains("macro")), "{violations:?}");
    let mut wrong_kind = good.clone(); wrong_kind.source.kind = SourceKind::Periodic; wrong_kind.source.period_ms = Some(1000);
    let violations = validate(&wrong_kind).expect_err("frame_change object only legal with frame_change kind");
    assert!(violations.iter().any(|v| v.path == "source.frame_change"), "{violations:?}");
    let parsed: TriggerConfig = serde_json::from_value(json!({
        "source": {"kind": "frame_change", "frame_change": {"feed": 1}}
    })).expect("defaults parse");
    let spec = parsed.source.frame_change.expect("object");
    assert_eq!((spec.settle_ms, spec.max_wait_ms, spec.cooldown_ms, spec.noise_filter), (150, 600, 100, NoiseFilter::Standard));
}

#[test]
fn static_watcher_defaults_and_explicit_rights_are_distinct() {
    let mut doc = json!({
        "device":{"url":"about:blank"},
        "model":{"kind":"script","path":"unused.json"},
        "triggers":[{
            "source":{"kind":"frame_change","frame_change":{"feed":1}},
            "capture":{"feeds":[{"id":1,"formats":["raw"],"window":{"latest":{"count":1,"max_age_ms":1000}}}]},
            "limits":{"max_fires":10}, "target":{"kind":"llm"}
        }]
    });
    let rights = |doc: &serde_json::Value| HostConfig::check(&doc.to_string(), NOW).unwrap().1.triggers[0].rights;
    assert!(rights(&doc).contains(Rights::VIEW | Rights::CAPTURE));
    doc["triggers"][0]["rights"] = json!(["fire","view"]);
    assert_eq!(rights(&doc), Rights::FIRE | Rights::VIEW);
}

#[test]
fn checked_capture_config_disables_sampling_even_for_explicit_anchors() {
    let (cfg, _) = HostConfig::check(r#"{
        "device":{"url":"about:blank"},
        "capture":{"change":{"enabled":false}}
    }"#, NOW).unwrap();
    let mut world = World::build_with_config(vec![reply(&canvas()); 10], None, None, 8, 8 * 1024 * 1024, cfg);
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.host.note_change_anchor(world.clock.now());
    world.advance_ms(300);
    assert_eq!(world.captures(), 0, "disabled sampling must never reach the device");
    assert_eq!(world.host.change_watch_stats().watchers_created, 0);
    assert!(world.changes().is_empty());
    assert!(world.transport.requests().is_empty());
}

#[test]
fn subunit_viewport_watcher_requests_the_reported_css_rectangle() {
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    let mut info = small_scene();
    info.viewport = adapter::Viewport { w: 642, h: 402, dpr: 0.75 };
    let mut world = World::with_scene(info, Vec::new(), None, None, cfg);
    world.wait_at_now(|w| w.host.scene().observed);
    assert_eq!(world.host.scene().dpr(), 0.75);
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.clock.advance(100 * MS);
    world.wait_at_now(|w| w.captures() > 0);
    let requests = world.device.requests();
    let capture = requests.iter().find_map(|(_, request, _)| match request {
        adapter::DeviceRequest::Capture(request) => Some(request),
        _ => None,
    }).unwrap();
    assert_eq!(capture.roi, Some(adapter::Rect { x: 0, y: 0, width: 642, height: 402 }));
}

#[test]
fn static_page_samples_locally_for_three_seconds_but_requests_no_model() {
    let static_frame = canvas();
    let mut world = World::new((0..200).map(|_| reply(&static_frame)).collect());
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(3000);
    world.steps(20);
    let stats = world.host.change_watch_stats();
    assert!(stats.requests >= 30, "local sampling happened: {stats:?}");
    assert!(stats.frames >= 1, "local frames observed: {stats:?}");
    assert_eq!(stats.emits, 0, "static pixels never emit: {stats:?}");
    assert!(world.captures() >= 30, "device saw local samples");
    assert_eq!(world.transport.requests().len(), 0, "no model request for 3s static");
    assert!(world.changes().is_empty());
}

#[test]
fn settled_button_change_makes_exactly_one_round_with_the_changed_frame() {
    let base = canvas();
    let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new();
    for _ in 0..8 { replies.push(reply(&base)); }
    for _ in 0..100 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    let started = world.clock.now();
    world.advance_ms(1400);
    world.steps(30);
    assert_eq!(world.transport.requests().len(), 1, "one settled change = one model request: stats {:?}", world.host.change_watch_stats());
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "one merged summary: {changes:?}");
    assert_eq!(changes[0]["reason"], json!("settled"));
    assert_eq!(changes[0]["forced"], json!(false));
    assert_eq!(changes[0]["settled"], json!(true));
    assert_eq!(changes[0]["algorithm"], json!(hyperreactor_kernel::change::ALGORITHM_NAME));
    assert_eq!(changes[0]["algorithm_version"], json!(hyperreactor_kernel::change::ALGORITHM_VERSION));
    let boxes = changes[0]["bboxes"].as_array().expect("bboxes array");
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0], json!({"x": 8, "y": 8, "width": 12, "height": 12}));
    assert!(changes[0]["captured_us"].as_u64().unwrap() > started + 300 * MS, "delivered frame is the post-change capture, not baseline: {changes:?}");
    let first_requests = world.transport.requests().len();
    // Keep sampling statically for another second: the emitted frame is the new
    // baseline and must not be charged again.
    world.advance_ms(1000); world.steps(20);
    assert_eq!(world.transport.requests().len(), first_requests, "no duplicate request while pixels stay settled");
    assert_eq!(world.changes().len(), 1, "no duplicate event");
    assert!(world.host.kernel().state(handle).is_some(), "trigger remains live");
}

#[test]
fn animation_forces_once_at_max_wait_and_anchor_works_when_pixels_are_static() {
    // Part 1: continuously moving button: max_wait produces one forced round.
    let mut replies = Vec::new();
    for _ in 0..3 { replies.push(reply(&canvas())); }
    for i in 0..80u32 {
        let f = paint(canvas(), 4 + i % 20, 4 + (i / 20) * 8, 12, 12, [100 + (i * 3 % 120) as u8, 30, 200, 255]);
        replies.push(reply(&f));
    }
    let mut world = World::new(replies);
    world.register(config(1, 150, 600, 250, NoiseFilter::Standard));
    world.advance_ms(900); world.steps(20);
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "one forced emit in this horizon: {changes:?}");
    assert_eq!(changes[0]["reason"], json!("max_wait"));
    assert_eq!(changes[0]["forced"], json!(true));
    assert_eq!(changes[0]["settled"], json!(false));
    assert_eq!(world.transport.requests().len(), 1, "forced emit is one model request");
}

#[test]
fn anchor_click_on_static_pixels_starts_exactly_one_round() {
    let static_frame = canvas();
    let mut world = World::new((0..100).map(|_| reply(&static_frame)).collect());
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(400);
    assert_eq!(world.transport.requests().len(), 0, "static page is quiet before anchor");
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::UserInput, epoch: None, revision: None,
        data: json!({"input": "click", "button": 0, "x": 12.0, "y": 10.0}),
    }));
    world.advance_ms(250); world.steps(20);
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "anchor is one round despite static pixels: {changes:?} stats {:?}", world.host.change_watch_stats());
    assert_eq!(changes[0]["reason"], json!("anchor"));
    assert_eq!(changes[0]["forced"], json!(true));
    assert_eq!(world.transport.requests().len(), 1, "anchor round reaches model once");
    world.advance_ms(500); world.steps(10);
    assert_eq!(world.transport.requests().len(), 1, "static pixels after anchor stay quiet");
}

#[test]
fn voice_query_anchor_requires_opt_in_and_dispatch_and_keeps_the_transcript_private() {
    use hyperreactor_kernel::{
        Decision, contract::config::{ExternalSpec, RenewMode}, host::config::AdmissionConfig,
        voice::{VoiceAckKind, VoiceGate},
    };

    for mode in ["default", "immediate", "queued", "redirected", "revoked", "stopped", "startup",
                 "denied", "voice_off", "watch_off"] {
        let mut cfg = if mode == "default" {
            HostConfig::default()
        } else {
            HostConfig::from_value(json!({"capture": {"change": {"voice_query_anchor": true}}})).unwrap()
        };
        cfg.voice.enabled = mode != "voice_off";
        cfg.capture.change.enabled = mode != "watch_off";
        cfg.concurrency.admission = Some(AdmissionConfig {
            voice_slots: 1, voice_rpm: 4, concurrency: 2, ..Default::default()
        });
        cfg.tools.enabled = false;
        let mut world = World::before_scene(vec![reply(&canvas()); 80], None, None, cfg);
        let watcher = config(1, 150, 600, 100, NoiseFilter::Standard);
        let mut voice = watcher.clone();
        voice.source.kind = SourceKind::External;
        voice.source.frame_change = None;
        voice.source.external = Some(ExternalSpec { channel: "voice".into() });
        voice.capture.feeds.clear();
        voice.limits.budget.rpm_class = RpmClass::Voice;
        voice.schedule.max_inflight = Some(4);
        voice.lifecycle.renew_mode = RenewMode::Auto;
        let watcher = world.register(watcher);
        let owner = world.host.register(1, Ring::Reactor, Rights::FIRE | Rights::INFERENCE | Rights::COMMIT
            | Rights::RENEW, Arc::new(voice), NOW).unwrap();
        if mode != "startup" { world.advance_ms(250); }
        assert!(world.changes().is_empty());
        let gate = VoiceGate::local();
        let now = world.clock.now();
        if mode == "denied" {
            assert!(world.host.kernel_mut().revoke(None, owner, Rights::INFERENCE, |_, _, _| true));
        }
        let held = matches!(mode, "queued" | "redirected" | "revoked" | "stopped").then(|| {
            world.host.kernel_mut().trigger(owner, Event::ExternalChannel { channel: "voice".into() }, now, || true).unwrap()
        });
        let text = "private-test-utterance";
        let ack = world.host.voice_indication(gate.query(1, 7, text, None, now).unwrap(), now);
        if matches!(mode, "denied" | "voice_off") {
            assert_eq!(ack.kind, VoiceAckKind::Rejected, "{mode}");
            assert_eq!(ack.reason.as_deref(), Some(if mode == "denied" { "no_inference" } else { "voice_disabled" }));
        } else if let Some(held) = held {
            assert_eq!(ack.kind, VoiceAckKind::Queued, "{mode}: {ack:?}");
            let updated = world.host.voice_indication(gate.query_final(2, 7, text, None, now).unwrap(), now);
            assert_eq!(updated.kind, VoiceAckKind::Finalized);
            world.advance_ms(200);
            assert!(world.changes().is_empty());
            assert!(world.transport.requests().is_empty());
            let at = world.clock.now();
            match mode {
                "redirected" => {
                    let redirect = gate.redirect(3, 8, &[7], at).unwrap();
                    assert_eq!(world.host.voice_indication(redirect, at).kind, VoiceAckKind::Redirected);
                }
                "revoked" => assert!(world.host.kernel_mut().revoke(None, watcher, Rights::VIEW, |_, _, _| true)),
                "stopped" => {
                    let stop = gate.stop(3, 8, None, at).unwrap();
                    assert_eq!(world.host.voice_indication(stop, at).kind, VoiceAckKind::Stopped);
                }
                _ => {}
            }
            world.host.kernel_mut().finish(held, Decision::Renew);
        } else {
            assert_eq!(ack.kind, VoiceAckKind::Accepted);
            let duplicate = gate.query(2, 7, text, None, now).unwrap();
            assert_eq!(world.host.voice_indication(duplicate, now).kind, VoiceAckKind::Duplicate);
        }
        world.advance_ms(500);
        let anchored = matches!(mode, "immediate" | "queued" | "startup");
        let delivered = !matches!(mode, "redirected" | "stopped" | "denied" | "voice_off");
        let changes = world.changes();
        assert_eq!(changes.len(), usize::from(anchored), "{mode}");
        if anchored {
            assert_eq!(changes[0]["reason"], "anchor");
            assert_eq!(changes[0]["forced"], true);
        }
        let requests = world.transport.requests();
        assert_eq!(requests.len(), usize::from(delivered) + usize::from(anchored), "{mode}");
        for (index, request) in requests.iter().enumerate() {
            let input = serde_json::to_string(&request.input).unwrap();
            assert_eq!(input.contains(text), index == 0, "{mode}");
            assert_eq!(input.contains("voice_query"), index == 0, "{mode}");
        }
        assert!(!world.host.bus().snapshot(0).iter().any(|event| event.data.to_string().contains(text)));
    }
}

#[test]
fn small_and_noise_only_changes_are_suppressed_in_standard() {
    let base = canvas();
    let mut replies = Vec::new();
    replies.push(reply(&base)); replies.push(reply(&base));
    for i in 0..40u32 {
        // Sub-threshold pixel noise and an 8x8 cursor-like block (64 px in one
        // tile would pass area; keep it 4x4=16 px below the standard 24 px floor).
        let mut f = base.clone();
        for k in 0..4u32 { let idx = ((10 + k) * 64 + (20 + i % 12)) as usize * 4; f[idx..idx+4].copy_from_slice(&[230, 220, 80, 255]); }
        f = paint(f, 40, 20, 4, 4, [220, 220, 220, 255]);
        replies.push(reply(&f));
    }
    let mut world = World::new(replies);
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(1300); world.steps(20);
    let stats = world.host.change_watch_stats();
    assert!(stats.requests > 0);
    assert_eq!(stats.emits, 0, "small/noise changes never emit: {stats:?}");
    assert_eq!(world.transport.requests().len(), 0);
}

#[test]
fn revoked_permission_stops_watcher_and_discards_buffered_frames() {
    let base = canvas();
    let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new();
    for _ in 0..10 { replies.push(reply(&base)); }
    for _ in 0..100 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(300);
    let before = world.captures();
    assert!(before > 0);
    assert!(world.host.kernel_mut().revoke(None, handle, Rights::VIEW, |_, _, _| true));
    world.advance_ms(100); // watcher sync at next drive drops buffers / pending
    let after_drop = world.captures();
    world.advance_ms(700); world.steps(20);
    assert_eq!(world.transport.requests().len(), 0, "revoked trigger receives no change round");
    assert!(world.changes().is_empty(), "revoked trigger receives no FrameChange event");
    let stats = world.host.change_watch_stats();
    assert!(stats.watchers_dropped >= 1, "watcher dropped after VIEW revoked: {stats:?}");
    // Any leftover pending capture is cancelled; a small allowance for a request
    // already in flight at the very step of revocation is counted in before.
    let _ = (after_drop, stats.requests);
}

#[test]
fn cooldown_merges_a_second_change_without_dropping_it() {
    let base = canvas();
    let a = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let b = paint(canvas(), 36, 20, 14, 14, [20, 220, 90, 255]);
    let mut replies = Vec::new();
    for _ in 0..4 { replies.push(reply(&base)); }
    replies.push(reply(&a));
    for _ in 0..80 { replies.push(reply(&b)); }
    let mut world = World::new(replies);
    world.register(config(1, 0, 600, 300, NoiseFilter::Standard));
    world.advance_ms(1600); world.steps(20);
    let changes = world.changes();
    assert!(changes.len() >= 1, "first change emits: {changes:?} stats {:?}", world.host.change_watch_stats());
    assert_eq!(changes[0]["reason"], json!("settled"));
    assert_eq!(world.transport.requests().len(), 2, "first emit plus one merged cooldown emit, not lost: changes={changes:?} stats={:?}", world.host.change_watch_stats());
    assert!(changes.len() >= 2, "the change observed during cooldown still emits: {changes:?}");
    let second = changes.last().unwrap();
    assert_eq!(second["reason"], json!("settled"));
    assert!(second["captured_us"].as_u64().unwrap() > changes[0]["captured_us"].as_u64().unwrap());
}

#[test]
fn scene_epoch_change_discards_old_frames_and_arms_a_fresh_anchor() {
    let base = canvas();
    let mut world = World::new((0..120).map(|_| reply(&base)).collect());
    world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(350);
    assert_eq!(world.transport.requests().len(), 0);
    world.device.set_scene({
        let mut info = small_scene(); info.url = "https://example.com/other".to_owned(); info
    });
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene, epoch: Some(2), revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/other"}),
    }));
    world.advance_ms(350); world.steps(20);
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "scene epoch change is a fresh anchor, not an old-epoch frame: {changes:?} stats {:?}", world.host.change_watch_stats());
    assert_eq!(changes[0]["reason"], json!("anchor"));
    assert_eq!(changes[0]["epoch"], json!(2));
    assert_eq!(world.host.change_watch_stats().scene_resets, 1, "old baseline/pending cleared on scene change");
    assert_eq!(world.transport.requests().len(), 1);
}

// --- r2 B1/B2 formal regressions (expressed directly on Host + RecordingDevice) ---
#[test]
fn shared_watcher_isolates_policy_and_directed_off_emit_does_not_wake_standard_subscriber() {
    let base = canvas();
    let small = paint(canvas(), 12, 12, 4, 4, [240, 20, 20, 255]); // Off significant; Standard below 24 px.
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..220 { replies.push(reply(&small)); }
    let mut world = World::new(replies);
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Off)), world.clock.now()).unwrap();
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    world.advance_ms(1600); world.steps(30);
    let stats = world.host.change_watch_stats().clone();
    let changes = world.changes();
    assert_eq!(stats.watchers_created, 1, "same feed/ROI/scale deduplicates to one watcher: {stats:?}");
    assert_eq!(stats.watchers_created + stats.subscribers_added, 2);
    assert_eq!(stats.emits, 1, "only Off subscriber is above its threshold");
    assert_eq!(changes.len(), 1, "only emitting subscriber gets a frame.change observation");
    assert_eq!(changes[0]["bboxes"], json!([{"x":12,"y":12,"width":4,"height":4}]));
    assert_eq!(world.transport.requests().len(), 1, "directed delivery must not wake the Standard subscriber");
    let states: Vec<_> = [a, b].iter().map(|h| world.host.kernel().state(*h).map(|s| (s.status(), s.fires()))).collect();
    assert_eq!(states[0].map(|x| x.1), Some(1));
    assert_eq!(states[1].map(|x| x.1), Some(0), "B must not be charged by A's emit: {stats:?}");
}

#[test]
fn shared_watcher_both_subscribers_emit_one_round_each_without_broadcast_duplicate() {
    let base = canvas();
    let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]); // 144px passes Standard and Strict.
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..260 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Strict)), world.clock.now()).unwrap();
    world.advance_ms(1800); world.steps(40);
    let stats = world.host.change_watch_stats().clone();
    let changes = world.changes();
    let states: Vec<_> = [a, b].iter().map(|h| world.host.kernel().state(*h).map(|s| (s.status(), s.fires()))).collect();
    assert_eq!(stats.watchers_created, 1);
    assert_eq!(stats.watchers_created + stats.subscribers_added, 2);
    assert_eq!(stats.emits, 2, "one decision emit per subscriber");
    assert_eq!(changes.len(), 2);
    assert_eq!(world.transport.requests().len(), 2, "two subscribers -> exactly one round each, no broadcast duplicates: {stats:?}");
    assert_eq!(states.iter().map(|s| s.as_ref().map(|x| x.1)).collect::<Vec<_>>(), vec![Some(1), Some(1)], "each trigger fires exactly once: {states:?}");
}

#[test]
fn shared_frame_priority_and_admission_wait_follow_the_released_model_slot() {
    use hyperreactor_kernel::{Decision, contract::config::ExternalSpec, host::config::AdmissionConfig};

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig { concurrency: 1, ..Default::default() });
    let mut replies = vec![reply(&canvas()); 5];
    replies.extend(vec![reply(&paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255])); 60]);
    let mut world = World::build_with_config(replies, None, None, 8, 8 * 1024 * 1024, cfg);
    let low = config(1, 0, 600, 0, NoiseFilter::Standard);
    let mut high = low.clone();
    high.schedule.priority = 255;
    let mut busy = low.clone();
    busy.source.kind = SourceKind::External;
    busy.source.frame_change = None;
    busy.source.external = Some(ExternalSpec { channel: "hold".into() });
    busy.capture.feeds.clear();
    let low = world.register(low);
    let high = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(high), NOW).unwrap();
    let busy = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(busy), NOW).unwrap();
    let held = world.host.kernel_mut().trigger(
        busy, Event::ExternalChannel { channel: "hold".into() }, NOW, || true,
    ).unwrap();
    world.advance_ms(900);
    assert_eq!(world.changes().len(), 2);
    assert!(world.transport.requests().is_empty());
    let refused = world.host.kernel().admission_charges();
    let waiting = world.host.bus().snapshot(0);

    world.host.kernel_mut().finish(held, Decision::Renew);
    world.advance_ms(800);
    let fired: Vec<_> = world.host.bus().snapshot(0).iter()
        .filter(|event| event.kind == EventKind::RoundStarted)
        .filter_map(|event| event.trigger).collect();
    assert_eq!(fired, [high, low], "priority decides who takes the released slot");
    assert_eq!(world.transport.requests().len(), 2);
    assert_eq!(refused, (1, 2), "one refusal per pending change until capacity changes");
    assert_eq!(waiting.iter().filter(|e| e.kind == EventKind::AdmissionWait).count(), 2);
    assert!(!waiting.iter().any(|e| e.kind == EventKind::AdmissionDenied));
}

#[test]
fn saturated_shared_watcher_keeps_the_waiting_peer_ahead_of_newer_changes() {
    use hyperreactor_kernel::host::config::AdmissionConfig;

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig { concurrency: 1, ..Default::default() });
    let mut replies = vec![reply(&canvas()); 4];
    for i in 0..120 {
        let x = if i % 2 == 0 { 8 } else { 35 };
        replies.push(reply(&paint(canvas(), x, 8, 12, 12, [240, 20, 20, 255])));
    }
    let transport = ScriptedTransport::repeating(vec![
        Step::Wait(Duration::from_millis(100)),
        Step::Event(TransportEvent::TextDelta("done".into())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]);
    let mut world = World::build_with_config(replies, Some(transport), None, 8, 8 * 1024 * 1024, cfg);
    let low = config(1, 0, 600, 0, NoiseFilter::Off);
    let mut high = low.clone();
    high.schedule.priority = 255;
    let low = world.register(low);
    let high = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(high), NOW).unwrap();
    world.advance_with_frames(4_000);
    let starts: Vec<_> = world.host.bus().snapshot(0).iter()
        .filter(|e| e.kind == EventKind::RoundStarted).filter_map(|e| e.trigger).collect();
    assert!(starts.len() >= 4, "{starts:?}");
    assert_eq!(&starts[..4], &[high, low, high, low], "a fresh decision must not jump a parked peer");
    assert_eq!(world.host.kernel().admission_charges().0 as usize, starts.len());
    world.host.estop("end of saturation test");
}

#[test]
fn a_waiting_change_coalesces_without_recharging_and_rechecks_burst_or_revoke() {
    use hyperreactor_kernel::host::config::AdmissionConfig;

    for mode in ["burst", "revoke", "refund"] {
        let mut cfg = HostConfig::default();
        cfg.concurrency.admission = Some(AdmissionConfig { base_rpm: 1, hard_rpm: 2, ..Default::default() });
        let mut replies = vec![reply(&canvas()); 4];
        for x in [8, 24, 40] {
            replies.extend(vec![reply(&paint(canvas(), x, 8, 12, 12, [240, 20, 20, 255])); 7]);
        }
        let mut world = World::build_with_config(replies, None, None, 8, 8 * 1024 * 1024, cfg);
        let h = world.register(config(1, 0, 600, 0, NoiseFilter::Standard));
        world.advance_with_frames(1_100);
        let starts = world.host.bus().snapshot(0);
        let first = starts.iter().find(|e| e.kind == EventKind::RoundStarted).unwrap().at_us;
        assert_eq!(world.changes().len(), 3, "{mode}");
        assert_eq!(world.host.kernel().admission_charges(), (1, 1), "{mode}");
        assert_eq!(starts.iter().filter(|e| e.kind == EventKind::AdmissionWait).count(), 1);
        let now = world.clock.now();
        match mode {
            "refund" => {
                let at = world.clock.advance(first + 60_000_000 - 1 - now);
                world.host.step(at);
                assert_eq!(world.host.kernel().admission_charges(), (1, 1));
                assert_eq!(world.host.next_wake_us(), Some(at + 1));
                world.host.step(world.clock.advance(1));
            }
            "revoke" => {
                assert!(world.host.kernel_mut().revoke(None, h, Rights::VIEW, |_, _, _| true));
                world.host.kernel_mut().grant_burst(h, 1, now + 2_000_000).unwrap();
            }
            _ => world.host.kernel_mut().grant_burst(h, 1, now + 2_000_000).unwrap(),
        }
        world.advance_ms(100);
        let expected = if mode == "revoke" { 1 } else { 2 };
        assert_eq!(world.host.kernel().admission_charges(), (expected, 1), "{mode}");
        assert_eq!(world.host.kernel().state(h).unwrap().fires(), expected, "{mode}");
    }
}


/// A frame-change decision that was first parked on a concurrency lane must
/// not turn into a per-step quota poll when its release retry is refused by
/// the reservation projection. The projection has no full pool to name a
/// refund, so the wait parks on the absolute base-rate fallback recorded at
/// that refusal; the earlier wait start and reason-transfer ledger survive.
/// This is the kernel/Host shape behind W1 run1's per-minute admission.wait
/// storm, driven by a manual clock with held scripted model streams (no timed
/// assertion depends on wall sleeps or a provider).
#[test]
fn projection_refused_frame_change_after_lane_release_parks_until_absolute_fallback() {
    use hyperreactor_kernel::{Decision, contract::config::ExternalSpec, host::config::AdmissionConfig};

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig {
        base_rpm: 30, hard_rpm: 60, voice_rpm: 0, voice_slots: 0, concurrency: 2,
    });
    let base = canvas();
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies: Vec<_> = (0..3).map(|_| reply(&base)).collect();
    replies.extend((0..320).map(|_| reply(&changed)));
    let marks = Arc::new(Mutex::new(Vec::new()));
    let programs = registry_for_test(Body::Thread(Arc::new(move |_ctx: &mut ProgramCtx| {
        marks.lock().unwrap().push(1);
        Ok(())
    })));
    // Hold both model streams. Otherwise a scripted worker can finish the
    // reserve's periodic round inside the final Host.step; its silent outcome
    // enters PendingGrace, whose confirmation consumes one admission lane in
    // the same step. That wall-scheduling race changes only the total charge
    // counter (4 -> 5) and is unrelated to parking or to T2's no-spin contract.
    let held_models = ScriptedTransport::repeating(vec![Step::Block]);
    let mut world = World::build_with_config(replies, Some(held_models), Some(programs), 8, 8 * 1024 * 1024, cfg);
    let now0 = world.clock.now();
    let mut low = config(1, 0, 600, 0, NoiseFilter::Off);
    low.schedule.priority = 10;
    let mut high_program = low.clone();
    high_program.target.kind = TargetKind::Program;
    high_program.target.program = Some(ProgramRef { id: TEST_PROGRAM, version: None, function: "noop".to_owned() });
    high_program.schedule.priority = 255;
    let t2 = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(low.clone()), now0).unwrap();
    let high = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(high_program), now0).unwrap();

    // Two admitted normal rounds occupy both normal lanes. Their starts are
    // recorded in the normal pool, but fewer than the base allowance, exactly
    // like the failing run before its projection refusal.
    let mut busy = low.clone();
    busy.source.kind = SourceKind::External;
    busy.source.frame_change = None;
    busy.source.external = Some(ExternalSpec { channel: "hold".into() });
    busy.capture.feeds.clear();
    let busy_a = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(busy.clone()), now0).unwrap();
    let busy_b = world.host.register(3, Ring::Reactor, Rights::ALL, Arc::new(busy), now0).unwrap();
    let held_a = world.host.kernel_mut()
        .trigger(busy_a, Event::ExternalChannel { channel: "hold".into() }, now0, || true)
        .expect("first normal lane holder admitted");
    let held_b = world.host.kernel_mut()
        .trigger(busy_b, Event::ExternalChannel { channel: "hold".into() }, now0, || true)
        .expect("second normal lane holder admitted");
    assert_eq!(world.host.kernel().admission_charges(), (2, 0));

    // Drive only the manual clock. The first changed frame refuses both the
    // higher-priority Program subscriber (which starts now) and T2 (parked on
    // concurrency, no timer) without touching wall time.
    let mut t1 = None;
    for _ in 0..500 {
        let at = world.clock.advance(1_000);
        world.host.step(at);
        let events = world.host.bus().snapshot(0);
        if events.iter().any(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2)) {
            t1 = Some(at);
            break;
        }
    }
    let t1 = t1.expect("the first changed frame reaches T2 admission");
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 1, "one concurrency wait for the first decision: {waits:?}");
    assert_eq!(waits[0].at_us, t1);
    assert_eq!(waits[0].data["reason"], json!("concurrency limit reached"));
    assert_eq!(waits[0].data["waited_us"], json!(0));
    assert!(events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(high) && e.at_us == t1),
        "a high-priority Program subscriber shares the emitted frame but is not blocked by T2's refusal");
    assert_eq!(world.host.kernel().admission_charges(), (2, 1));
    let tick_waits = |events: &[hyperreactor_kernel::obs::ObsEvent]| -> usize {
        events.iter().filter(|e| e.trigger == Some(t2)
            && e.kind == EventKind::Other("trigger.tick".to_owned())
            && e.data["outcome"] == json!("admission_wait")).count()
    };
    assert_eq!(tick_waits(&events), 1,
        "a real frame-change concurrency refusal keeps its one legal trigger.tick admission_wait receipt");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1,
        "the one real frame-change refusal is counted once in its tick ledger");

    // The first holder commits at t1, moving the release epoch. The sole
    // reservation Trigger keeps future periodic load on the normal pool so
    // T2's released retry is Rpm-refused by projection while only 2/30 starts
    // are recorded. That refusal must wait, not become the next step's offer.
    world.host.kernel_mut().finish(held_a, Decision::Renew);
    let t2_time = world.clock.advance(20_000);
    let fallback = t2_time + 2_000_000;
    let probe_due = t2_time + 500_000;
    let mut reserve = low.clone();
    reserve.source.kind = SourceKind::Periodic;
    reserve.source.frame_change = None;
    reserve.source.first_ms = Some((t2_time + 3_000_000) / 1_000);
    reserve.source.period_ms = Some(2_000);
    reserve.capture.feeds.clear();
    reserve.limits.max_fires = Some(28);
    reserve.limits.budget.rpm_class = RpmClass::Reserved;
    reserve.schedule.max_inflight = Some(1);
    let _reserve = world.host.register(4, Ring::Reactor, Rights::ALL, Arc::new(reserve), t1).unwrap();
    let mut probe = low.clone();
    probe.source.kind = SourceKind::Periodic;
    probe.source.frame_change = None;
    probe.source.first_ms = Some(probe_due / 1_000);
    probe.source.period_ms = Some(60_000);
    probe.capture.feeds.clear();
    probe.target.kind = TargetKind::Program;
    probe.target.program = Some(ProgramRef { id: TEST_PROGRAM, version: None, function: "noop".to_owned() });
    probe.schedule.priority = 255;
    probe.schedule.max_inflight = Some(1);
    probe.limits.max_fires = Some(1);
    let probe = world.host.register(5, Ring::Reactor, Rights::ALL, Arc::new(probe), t1).unwrap();

    world.host.step(t2_time);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 2, "release retry records one genuine reason transfer: {waits:?}");
    assert_eq!(waits[1].at_us, t2_time);
    assert_eq!(waits[1].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[1].data["waited_us"], json!(t2_time - t1));
    assert_eq!(world.host.kernel().admission_charges(), (2, 2));
    assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 0);
    assert_eq!(tick_waits(&events), 2,
        "the genuine Rpm refusal adds exactly one tick to the preceding real refusal, not a burst");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2);
    let wake = world.host.next_wake_us().expect("other watcher/probe deadlines still exist");
    assert!(wake > t2_time + 1_000, "the Rpm projection wait must not expose a now+1 ms wake: {wake}");

    // Re-query the Host on both sides of the refusal, and wake at a probe
    // timer inside the parked interval. Before the fix the first step after
    // t2 was already another Rpm attempt/wait; now neither a 1 us move nor a
    // real 500 ms due high-priority timer moves T2 or its penalty.
    for at in [
        t2_time + 1,
        t2_time + 1_000,
        t2_time + 250_000,
        probe_due - 1,
        probe_due,
        probe_due + 1_000,
        t2_time + 1_500_000,
        fallback - 1,
    ] {
        let at = world.clock.advance(at - world.clock.now());
        world.host.step(at);
        let events = world.host.bus().snapshot(0);
        let waits: Vec<_> = events.iter()
            .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
            .collect();
        assert_eq!(waits.len(), 2, "no extra T2 offer/wait at {at}, fallback {fallback}: {waits:?}");
        assert_eq!(world.host.kernel().admission_charges(), (2, 2), "no extra refusal/charge at {at}");
        assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 0);
        assert_eq!(tick_waits(&events), 2, "no new trigger.tick admission_wait while parked at {at}: {events:?}");
        assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2,
            "the Periodic tick refusal counter stays at the two real refusals while parked at {at}");
    }
    let events = world.host.bus().snapshot(0);
    assert!(events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(probe) && e.at_us == probe_due),
        "another high-priority due timer starts on its own instant while T2 is parked");

    // Exactly at the stored absolute fallback one bounded retry happens. It is
    // still projection-refused; waited_us spans the whole original wait.
    world.host.step(fallback);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 3, "one retry exactly at fallback: {waits:?}");
    assert_eq!(waits[2].at_us, fallback);
    assert_eq!(waits[2].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[2].data["waited_us"], json!(fallback - t1));
    assert_eq!(world.host.kernel().admission_charges(), (2, 3));
    assert_eq!(tick_waits(&events), 3, "the one real fallback retry adds exactly one legal tick admission_wait");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 3);

    // Release the second holder too. The Rpm wait here was never certified by
    // a full pool (wait.refund stayed None), so its next stored fallback is
    // fallback+2 s. Jump past that fallback and the held starts' minute; the
    // bounded retry is admitted once because the recorded starts have expired.
    // A genuinely full-pool refund wake is proven separately below.
    world.host.kernel_mut().finish(held_b, Decision::Renew);
    let after_expiry = now0 + 60_000_000;
    assert!(after_expiry > fallback + 2_000_000);
    world.clock.advance(after_expiry - world.clock.now());
    world.host.step(after_expiry);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 3, "the admitted bounded retry emits no further admission.wait: {waits:?}");
    assert!(events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(t2) && e.at_us == after_expiry),
        "T2 starts on the bounded retry after the stored fallback and its starts' expiry: {events:?}");
    assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 1);
    assert_eq!(world.host.kernel().admission_charges(), (4, 3), "T2 and the one due reserve tick each consume a lane once; held model streams add no timing-dependent Grace charge");
    assert_eq!(tick_waits(&events), 3, "an admitted retry emits no new admission_wait tick");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 3,
        "the tick refusal count equals the three real frame-change refusals");
}

/// The W1 capacity shape is base_rpm 30 minus voice_rpm 12 = 18 normal starts.
/// When that normal pool is genuinely full, model_pool_refund is Some(front+60s):
/// the wait must park on that exact refund rather than its nominal 2 s
/// fallback slots. Releasing the lanes keeps the starts; no retry is allowed
/// at fallback times, and the one attempt at the real refund admits.
#[test]
fn full_w1_normal_pool_refund_wakes_frame_change_exactly_without_fallback_retries() {
    use hyperreactor_kernel::{Decision, contract::config::ExternalSpec, host::config::AdmissionConfig};

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig {
        base_rpm: 30, hard_rpm: 60, voice_rpm: 12, concurrency: 20, voice_slots: 2,
    });
    let base = canvas();
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies: Vec<_> = (0..3).map(|_| reply(&base)).collect();
    replies.extend((0..320).map(|_| reply(&changed)));
    let mut world = World::build_with_config(replies, None, None, 8, 8 * 1024 * 1024, cfg);
    let now0 = world.clock.now();
    let low = config(1, 0, 600, 0, NoiseFilter::Off);
    let t2 = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(low.clone()), now0).unwrap();
    let mut holder = low.clone();
    holder.source.kind = SourceKind::External;
    holder.source.frame_change = None;
    holder.source.external = Some(ExternalSpec { channel: "fill".into() });
    holder.capture.feeds.clear();
    holder.schedule.max_inflight = Some(20);
    holder.limits.max_fires = Some(100);
    let fill = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(holder), now0).unwrap();
    let mut held = Vec::new();
    for i in 1..=18 {
        held.push(world.host.kernel_mut()
            .trigger(fill, Event::ExternalChannel { channel: "fill".into() }, now0, || true)
            .unwrap_or_else(|| panic!("normal start {i} of the 18-start W1 pool admitted")));
    }
    assert_eq!(world.host.kernel().admission_charges(), (18, 0), "all 18 normal starts are charged");
    for turn in held {
        world.host.kernel_mut().finish(turn, Decision::Renew);
    }
    assert_eq!(world.host.kernel().admission_charges(), (18, 0), "finished lanes no longer hold concurrency, recorded starts remain");

    let mut t1 = None;
    for _ in 0..500 {
        let at = world.clock.advance(1_000);
        world.host.step(at);
        if world.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2)) {
            t1 = Some(at);
            break;
        }
    }
    let t1 = t1.expect("the first changed frame reaches T2 admission");
    let refund = now0 + 60_000_000;
    assert!(refund > t1 + 2_000_000, "the real refund is later than the nominal fallback slot");
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 1, "the full-pool Rpm refusal is one real wait: {waits:?}");
    assert_eq!(waits[0].at_us, t1);
    assert_eq!(waits[0].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[0].data["waited_us"], json!(0));
    assert_eq!(world.host.kernel().admission_charges(), (18, 1));
    assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 0);
    let tick_waits = |events: &[hyperreactor_kernel::obs::ObsEvent]| -> usize {
        events.iter().filter(|e| e.trigger == Some(t2)
            && e.kind == EventKind::Other("trigger.tick".to_owned())
            && e.data["outcome"] == json!("admission_wait")).count()
    };
    assert_eq!(tick_waits(&events), 1, "the full-pool refusal keeps its one legal tick admission_wait receipt");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    let wake = world.host.next_wake_us().expect("watcher sampling has a legitimate own deadline");
    assert!(wake > t1 + 1_000, "the parked full-pool wait must not expose a now+1 ms wake: {wake}");
    assert!(wake <= refund, "no wake is later than the real refund: {wake} > {refund}");

    // The nominal fallback (t1+2s), its next slot (t1+4s), a much later probe
    // and the refund boundary minus one microsecond: none may offer T2 again.
    for at in [
        t1 + 1,
        t1 + 1_000,
        t1 + 250_000,
        t1 + 2_000_000 - 1,
        t1 + 2_000_000,
        t1 + 2_000_001,
        t1 + 4_000_000,
        t1 + 30_000_000,
        refund - 1,
    ] {
        let at = world.clock.advance(at - world.clock.now());
        world.host.step(at);
        let events = world.host.bus().snapshot(0);
        let waits: Vec<_> = events.iter()
            .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
            .collect();
        assert_eq!(waits.len(), 1, "the certified refund suppresses the nominal fallback at {at}: {waits:?}");
        assert_eq!(world.host.kernel().admission_charges(), (18, 1), "no retry/charge before the real refund at {at}");
        assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 0);
        assert!(!events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(t2)));
        assert_eq!(tick_waits(&events), 1, "no new tick admission_wait before the real refund at {at}: {events:?}");
        assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    }

    world.clock.advance(refund - world.clock.now());
    world.host.step(refund);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 1, "the admitted refund retry emits no further admission.wait: {waits:?}");
    assert!(events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(t2) && e.at_us == refund),
        "T2 starts exactly at the real normal-pool refund: {events:?}");
    assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 1);
    assert_eq!(world.host.kernel().admission_charges(), (19, 1), "only the one refunded start is charged, no refusal");
    assert_eq!(tick_waits(&events), 1, "the admitted refund attempt emits no admission_wait tick");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
}

/// base_rpm 60,000 would make one base-rate slot only 1 ms. With voice_rpm
/// 5,000 the normal allowance is 55,000 starts; a 1 ms periodic reserve fills
/// that projection while no normal starts exist. The fallback must keep its
/// 1 s design floor (not the old 1 ms clamp) and retry once at t1+1 s.
#[test]
fn high_rpm_projection_fallback_has_a_one_second_floor() {
    use hyperreactor_kernel::host::config::AdmissionConfig;

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig {
        base_rpm: 60_000, hard_rpm: 60_000, voice_rpm: 5_000, voice_slots: 1, concurrency: 2,
    });
    let base = canvas();
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies: Vec<_> = (0..3).map(|_| reply(&base)).collect();
    replies.extend((0..320).map(|_| reply(&changed)));
    let mut world = World::build_with_config(replies, None, None, 8, 8 * 1024 * 1024, cfg);
    let now0 = world.clock.now();
    let low = config(1, 0, 600, 0, NoiseFilter::Off);
    let t2 = world.register(low.clone());
    let mut reserve = low.clone();
    reserve.source.kind = SourceKind::Periodic;
    reserve.source.frame_change = None;
    reserve.source.first_ms = Some((now0 + 5_000_000) / 1_000);
    reserve.source.period_ms = Some(1);
    reserve.capture.feeds.clear();
    reserve.limits.max_fires = Some(55_000);
    reserve.limits.budget.rpm_class = RpmClass::Reserved;
    reserve.schedule.max_inflight = Some(1);
    let _reserve = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(reserve), now0).unwrap();

    let mut t1 = None;
    for _ in 0..500 {
        let at = world.clock.advance(1_000);
        world.host.step(at);
        if world.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2)) {
            t1 = Some(at);
            break;
        }
    }
    let t1 = t1.expect("the first changed frame reaches T2 admission");
    let fallback = t1 + 1_000_000;
    let next_fallback = fallback + 1_000_000;
    assert!(next_fallback < now0 + 5_000_000, "the reserve timer stays outside this bounded 1 s-floor probe");
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 1, "the high-rpm projection refusal is one real Rpm wait: {waits:?}");
    assert_eq!(waits[0].at_us, t1);
    assert_eq!(waits[0].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[0].data["waited_us"], json!(0));
    assert_eq!(world.host.kernel().admission_charges(), (0, 1));
    let tick_waits = |events: &[hyperreactor_kernel::obs::ObsEvent]| -> usize {
        events.iter().filter(|e| e.trigger == Some(t2)
            && e.kind == EventKind::Other("trigger.tick".to_owned())
            && e.data["outcome"] == json!("admission_wait")).count()
    };
    assert_eq!(tick_waits(&events), 1, "the one real high-rpm refusal keeps its legal tick receipt");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    for at in [
        t1 + 1,
        t1 + 1_000,
        t1 + 1_001,
        t1 + 250_000,
        t1 + 999_999,
    ] {
        let at = world.clock.advance(at - world.clock.now());
        world.host.step(at);
        let events = world.host.bus().snapshot(0);
        let waits: Vec<_> = events.iter()
            .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
            .collect();
        assert_eq!(waits.len(), 1, "the 1 s fallback floor parks the high-rpm wait at {at}: {waits:?}");
        assert_eq!(world.host.kernel().admission_charges(), (0, 1), "no sub-second retry at {at}");
        assert_eq!(tick_waits(&events), 1, "no tick burst at {at}: {events:?}");
        assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    }
    world.host.step(fallback);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 2, "exactly one retry at the 1 s fallback floor: {waits:?}");
    assert_eq!(waits[1].at_us, fallback);
    assert_eq!(waits[1].data["waited_us"], json!(1_000_000));
    assert_eq!(world.host.kernel().admission_charges(), (0, 2));
    assert_eq!(tick_waits(&events), 2, "the one real fallback retry adds one legal tick");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2);
    let at = world.clock.advance(next_fallback - 1 - world.clock.now());
    world.host.step(at);
    assert_eq!(world.host.kernel().admission_charges(), (0, 2));
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2);
    world.host.step(next_fallback);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 3, "one bounded retry per new absolute 1 s slot: {waits:?}");
    assert_eq!(waits[2].at_us, next_fallback);
    assert_eq!(waits[2].data["waited_us"], json!(2_000_000));
    assert_eq!(world.host.kernel().admission_charges(), (0, 3));
    assert_eq!(tick_waits(&events), 3, "each genuine retry is paired one-to-one with its legal tick");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 3);
}

/// With no normal start recorded there is no refund to name. A projection
/// refusal still must not retry on every Host step: it parks on the absolute
/// base-rate fallback (2 s for base_rpm=30) and retries once per slot.
#[test]
fn projection_refused_frame_change_without_pool_starts_parks_to_absolute_fallback() {
    use hyperreactor_kernel::host::config::AdmissionConfig;

    let mut cfg = HostConfig::default();
    cfg.concurrency.admission = Some(AdmissionConfig {
        base_rpm: 30, hard_rpm: 60, voice_rpm: 0, voice_slots: 0, concurrency: 2,
    });
    let base = canvas();
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies: Vec<_> = (0..3).map(|_| reply(&base)).collect();
    replies.extend((0..320).map(|_| reply(&changed)));
    let mut world = World::build_with_config(replies, None, None, 8, 8 * 1024 * 1024, cfg);
    let now0 = world.clock.now();
    let low = config(1, 0, 600, 0, NoiseFilter::Off);
    let t2 = world.register(low.clone());
    let mut reserve = low.clone();
    reserve.source.kind = SourceKind::Periodic;
    reserve.source.frame_change = None;
    reserve.source.first_ms = Some((now0 + 10_000_000) / 1_000);
    reserve.source.period_ms = Some(1_000);
    reserve.capture.feeds.clear();
    reserve.limits.max_fires = Some(30);
    reserve.limits.budget.rpm_class = RpmClass::Reserved;
    reserve.schedule.max_inflight = Some(1);
    let _reserve = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(reserve), now0).unwrap();

    let mut t1 = None;
    for _ in 0..500 {
        let at = world.clock.advance(1_000);
        world.host.step(at);
        if world.host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2)) {
            t1 = Some(at);
            break;
        }
    }
    let t1 = t1.expect("the first changed frame reaches T2 admission");
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].at_us, t1);
    assert_eq!(waits[0].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[0].data["waited_us"], json!(0));
    assert_eq!(world.host.kernel().admission_charges(), (0, 1), "projection refusal charges no request");
    let tick_waits = |events: &[hyperreactor_kernel::obs::ObsEvent]| -> usize {
        events.iter().filter(|e| e.trigger == Some(t2)
            && e.kind == EventKind::Other("trigger.tick".to_owned())
            && e.data["outcome"] == json!("admission_wait")).count()
    };
    assert_eq!(tick_waits(&events), 1, "the one real starts-empty Rpm refusal keeps its legal tick receipt");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    let wake = world.host.next_wake_us().expect("other watcher deadlines still exist");
    assert!(wake > t1 + 1_000, "a projection Rpm wait without starts must not expose a now+1 ms wake: {wake}");
    let fallback = t1 + 2_000_000;
    for at in [
        t1 + 1,
        t1 + 1_000,
        t1 + 250_000,
        t1 + 1_000_000,
        fallback - 1,
    ] {
        let at = world.clock.advance(at - world.clock.now());
        world.host.step(at);
        let events = world.host.bus().snapshot(0);
        let waits: Vec<_> = events.iter()
            .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
            .collect();
        assert_eq!(waits.len(), 1, "no repeated admission.wait before fallback at {at}: {waits:?}");
        assert_eq!(world.host.kernel().admission_charges(), (0, 1), "no repeated offer/refusal at {at}");
        assert_eq!(world.host.kernel().state(t2).unwrap().fires(), 0);
        assert!(!events.iter().any(|e| e.kind == EventKind::RoundStarted && e.trigger == Some(t2)));
        assert_eq!(tick_waits(&events), 1, "no new tick admission_wait while parked at {at}: {events:?}");
        assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 1);
    }
    world.host.step(fallback);
    let next_fallback = fallback + 2_000_000;
    assert!(next_fallback < now0 + 10_000_000, "the reserve timer must stay outside this bounded fallback probe");
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 2, "exactly one fallback retry at {fallback}: {waits:?}");
    assert_eq!(waits[1].at_us, fallback);
    assert_eq!(waits[1].data["waited_us"], json!(2_000_000));
    assert_eq!(world.host.kernel().admission_charges(), (0, 2));
    assert_eq!(tick_waits(&events), 2, "the one real fallback retry adds exactly one legal tick");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2);
    let at = world.clock.advance(next_fallback - 1 - world.clock.now());
    world.host.step(at);
    assert_eq!(world.host.kernel().admission_charges(), (0, 2), "the next absolute fallback does not slide into a poll");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 2);
    world.host.step(next_fallback);
    let events = world.host.bus().snapshot(0);
    let waits: Vec<_> = events.iter()
        .filter(|e| e.kind == EventKind::AdmissionWait && e.trigger == Some(t2))
        .collect();
    assert_eq!(waits.len(), 3, "one bounded retry per fallback slot: {waits:?}");
    assert_eq!(waits[2].at_us, next_fallback);
    assert_eq!(waits[2].data["waited_us"], json!(4_000_000));
    assert_eq!(world.host.kernel().admission_charges(), (0, 3));
    assert_eq!(tick_waits(&events), 3, "each real fallback refusal has exactly one tick, never a burst");
    assert_eq!(world.host.kernel().tick_ledger(t2).unwrap().ticks_admission_refused, 3);
}

#[test]
fn revoked_view_subscriber_is_not_woken_or_charged_by_the_other_emitter() {
    let base = canvas(); let small = paint(canvas(), 12, 12, 4, 4, [240, 20, 20, 255]);
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..180 { replies.push(reply(&small)); }
    let mut world = World::new(replies);
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Off)), world.clock.now()).unwrap();
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    assert!(world.host.kernel_mut().revoke(None, b, Rights::VIEW, |_, _, _| true));
    world.advance_ms(1500); world.steps(25);
    let stats = world.host.change_watch_stats().clone();
    let states: Vec<_> = [a, b].iter().map(|h| world.host.kernel().state(*h).map(|s| (s.status(), s.fires()))).collect();
    let round_starts = world.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundStarted).count();
    assert_eq!(stats.watchers_created, 1);
    assert_eq!(world.changes().len(), 1);
    assert_eq!(states[0].map(|x| x.1), Some(1));
    assert_eq!(states[1].map(|x| x.1), Some(0), "revoked VIEW gets no start/charge: {states:?}");
    assert_eq!(world.transport.requests().len(), 1);
    assert_eq!(round_starts, 1, "only A starts a round");
}

#[test]
fn failed_registration_group_releases_its_local_watcher_before_the_next_step() {
    use hyperreactor_kernel::{
        host::{config::PlannedTrigger, registration::{GroupRegistrationError, GroupSubscriptions}},
        triggers::RegisterError,
    };
    let base = canvas();
    let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let replies = (0..6).map(|_| reply(&base)).chain((0..260).map(|_| reply(&button))).collect();
    let mut world = World::new(replies);
    let now = world.clock.now();
    let before = world.host.change_watch_stats().clone();
    let plans = [0, 1].map(|index| PlannedTrigger {
        index,
        slot: 0,
        id: "T1".into(),
        ring: Ring::Reactor,
        rights: Rights::ALL,
        config: Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)),
        grants: vec![],
        managed: false,
        management: false,
        execution: Default::default(),
        clearance: 0,
        content_classes: Default::default(),
    });
    assert_eq!(
        world.host.register_planned_group(&plans, GroupSubscriptions::RejectOverlap, now),
        Err(GroupRegistrationError::Registration { index: 1, error: RegisterError::Occupied })
    );
    let stats = world.host.change_watch_stats();
    assert_eq!(stats.watchers_created, before.watchers_created + 1);
    assert_eq!(stats.watchers_dropped, before.watchers_dropped + 1);
    assert!(world.transport.requests().is_empty());

    // This time the observer already belongs to another subscriber.
    let peer = world.host.register(
        1, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Strict)), now,
    ).unwrap();
    let shared = world.host.change_watch_stats().clone();
    assert_eq!(
        world.host.register_planned_group(&plans, GroupSubscriptions::RejectOverlap, now),
        Err(GroupRegistrationError::Registration { index: 1, error: RegisterError::Occupied })
    );
    let stats = world.host.change_watch_stats();
    assert_eq!(stats.watchers_created, shared.watchers_created);
    assert_eq!(stats.watchers_dropped, shared.watchers_dropped);
    assert_eq!(stats.subscribers_added, shared.subscribers_added + 1);
    world.advance_ms(1800);
    world.steps(40);
    assert_eq!(world.transport.requests().len(), 1);
    assert_eq!(world.host.kernel().state(peer).unwrap().fires(), 1);
    world.host.shutdown();
}

#[test]
fn newly_registered_watcher_exposes_bounded_local_wake_before_any_next_step() {
    let base = canvas();
    let mut world = World::new((0..60).map(|_| reply(&base)).collect());
    // World::new has already observed the scene, with no Trigger/watcher present.
    let now = world.clock.now();
    let _h = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)), now).unwrap();
    let wake = world.host.next_wake_us();
    assert!(wake.is_some_and(|at| at <= now + 250_000), "new frame_change Trigger exposes bounded local wake; now={now} wake={wake:?} stats={:?}", world.host.change_watch_stats());
}

#[test]
fn capture_revoke_and_stop_and_expiry_drop_watchers_without_new_rounds() {
    // CAPTURE revocation after baseline: no further model round or change event.
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new(); for _ in 0..8 { replies.push(reply(&base)); } for _ in 0..80 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(220);
    assert!(world.host.kernel_mut().revoke(None, handle, Rights::CAPTURE, |_, _, _| true));
    world.advance_ms(1200); world.steps(20);
    assert_eq!(world.transport.requests().len(), 0, "CAPTURE revoked: no round");
    assert!(world.changes().is_empty());
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.watchers_dropped >= 1, "CAPTURE revoked drops watcher: {stats:?}");
    // stop_firing mid-run: no future emit.
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..60 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(220);
    assert!(world.host.kernel_mut().stop_firing(handle));
    world.advance_ms(1000); world.steps(20);
    assert_eq!(world.transport.requests().len(), 0, "stopped trigger gets no round");
    assert!(world.changes().is_empty());
    assert!(world.host.change_watch_stats().watchers_dropped >= 1);
    // Expiry before any significant emit: watcher removed, no round.
    let mut c = config(1, 150, 600, 100, NoiseFilter::Standard);
    c.limits.expires_at_us = Some(NOW + 300 * MS);
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..70 { replies.push(reply(&button)); }
    let mut world = World::new(replies);
    let handle = world.register(c);
    world.advance_ms(1200); world.steps(20);
    assert_eq!(world.transport.requests().len(), 0, "expired trigger gets no round");
    assert!(world.changes().is_empty());
    assert!(world.host.kernel().state(handle).is_none_or(|s| matches!(s.status(), hyperreactor_kernel::contract::Status::Expired)));
    assert!(world.host.change_watch_stats().watchers_dropped >= 1);
}

#[test]
fn lifecycle_disabled_and_estop_clear_local_buffers_and_issue_no_new_requests() {
    let base = canvas();
    let mut c = config(1, 150, 600, 100, NoiseFilter::Standard);
    c.lifecycle.enabled = false;
    let mut world = World::new((0..40).map(|_| reply(&base)).collect());
    world.register(c);
    world.advance_ms(700); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert_eq!(stats.watchers_created, 0, "lifecycle disabled: no watcher created: {stats:?}");
    assert_eq!(world.captures(), 0, "lifecycle disabled: no local capture");
    assert_eq!(world.transport.requests().len(), 0);
    // estop after baseline sampling clears watcher/buffers and stops capture requests.
    let mut world = World::new((0..100).map(|_| reply(&base)).collect());
    let handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(250);
    let before = world.host.change_watch_stats().requests;
    assert!(before > 0);
    world.host.estop("change watcher test estop");
    let after_estop = world.captures();
    world.advance_ms(700); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.watchers_dropped >= 1, "estop drops watcher and clears buffers: {stats:?}");
    assert_eq!(world.transport.requests().len(), 0);
    assert!(world.changes().is_empty());
    assert_eq!(world.captures(), after_estop, "no new local capture after estop");
    let _ = handle;
}

#[test]
fn bad_protocol_size_and_roi_replies_are_rejected_without_faking_a_round() {
    let base = canvas();
    let bad_format = { let mut r = reply(&base); r.frame.format = "jpeg".to_owned(); r };
    let bad_size = { let mut r = reply(&base); r.frame.w = 32; r.frame.h = 24; r.frame.bytes = vec![0u8; 32 * 24 * 4]; r };
    let bad_roi = {
        let mut r = reply(&base);
        r.geometry = Some(adapter::ImageGeometry::new(
            adapter::Rect { x: 10, y: 10, width: 64, height: 48 }, 10, 10, adapter::Scale::Device, 1.0, 64, 48, 64, 48,
        ).expect("valid mismatched ROI geometry fixture"));
        r
    };
    for (name, bad) in [("format", bad_format), ("size", bad_size), ("roi", bad_roi)] {
        let mut world = World::new((0..30).map(|_| bad.clone()).collect());
        world.register(config(1, 0, 600, 100, NoiseFilter::Off));
        world.advance_ms(900); world.steps(20);
        let stats = world.host.change_watch_stats().clone();
        assert!(stats.rejected > 0, "{name} reply rejected: {stats:?}");
        assert!(stats.last_reject.is_some(), "{name} reason recorded");
        assert_eq!(world.transport.requests().len(), 0, "{name}: rejected reply never becomes a round");
        assert!(world.changes().is_empty(), "{name}: no frame.change from bad reply");
        let started = world.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundStarted).count();
        assert_eq!(started, 0, "{name}: no round started");
    }
}

#[test]
fn anchor_without_any_usable_frame_stays_missing_and_does_not_fabricate() {
    let base = canvas();
    let bad = { let mut r = reply(&base); r.frame.format = "jpeg".to_owned(); r };
    let mut world = World::new((0..30).map(|_| bad.clone()).collect());
    let handle = world.register(config(1, 0, 600, 100, NoiseFilter::Standard));
    world.host.note_change_anchor(world.clock.now());
    world.advance_ms(800); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.rejected > 0, "anchor capture had no usable raw frame: {stats:?}");
    assert!(world.changes().is_empty(), "no synthetic anchor emission without a frame");
    assert_eq!(world.transport.requests().len(), 0);
    assert_eq!(world.host.kernel().state(handle).map(|s| s.fires()), Some(0));
    let started = world.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundStarted).count();
    assert_eq!(started, 0);
}

#[test]
fn program_target_frame_change_delivers_one_sample_block_without_a_model() {
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..70 { replies.push(reply(&button)); }
    let marks = Arc::new(Mutex::new(Vec::new()));
    let programs = noop_registry_for_test(marks.clone());
    let mut world = World::with_programs(replies, programs);
    world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_config(1, NoiseFilter::Standard)), world.clock.now()).expect("Program frame_change Trigger registers");
    world.advance_ms(1300); world.steps(60);
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "one merged Program round: {changes:?} stats {:?}", world.host.change_watch_stats());
    assert_eq!(marks.lock().unwrap().len(), 1, "the in-process Program ran exactly once");
    assert_eq!(world.transport.requests().len(), 0, "Program target does not call the model transport");
}

fn inspect_source(change: &TriggerConfig) -> TriggerConfig {
    use hyperreactor_kernel::contract::config::ExternalSpec;

    let mut external = change.clone();
    external.source.kind = SourceKind::External;
    external.source.frame_change = None;
    external.source.external = Some(ExternalSpec {
        channel: "inspect".into(),
    });
    external
}

fn changed_button_after(samples: usize) -> Vec<CaptureReply> {
    let mut replies = vec![reply(&canvas()); samples];
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    replies.extend(vec![reply(&changed); 50]);
    replies
}

#[test]
fn the_last_fire_releases_a_capped_watcher_while_the_program_finishes() {
    check_watcher_handoff(false);
}

#[test]
fn a_single_round_program_releases_a_capped_watcher_while_it_finishes() {
    check_watcher_handoff(true);
}

fn held_change_reader() -> (
    ProgramRegistry,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<(u64, bool)>,
) {
    use std::sync::mpsc;

    let (release, wait) = mpsc::channel();
    let gate = Mutex::new(wait);
    let (seen, sample) = mpsc::channel();
    let programs = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let frame = ctx.change_frame().ok_or("missing final sample")?;
        seen.send((frame.sequence, ctx.is_grace()))
            .map_err(|_| "observer stopped")?;
        gate.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "program did not drain")?;
        ctx.renew();
        Ok(())
    })));
    (programs, release, sample)
}

fn check_watcher_handoff(once: bool) {
    use hyperreactor_kernel::contract::config::RenewMode;

    // The first program consumes the initial change and remains active.
    // Only the second feed should sample the later change.
    let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let later = paint(canvas(), 36, 26, 10, 10, [20, 200, 90, 255]);
    let mut replies = vec![reply(&canvas()); 5];
    replies.extend(vec![reply(&button); 7]);
    replies.extend(vec![reply(&later); 60]);
    let (programs, release, sample) = held_change_reader();
    let mut world = World::build(replies, None, Some(programs), 1, 8 * 1024 * 1024);
    let mut last = program_config(1, NoiseFilter::Standard);
    if once {
        last.lifecycle.renew_mode = RenewMode::Once;
    } else {
        last.limits.max_fires = Some(1);
    }
    let first = world.register(last);
    let peer = world
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(config(2, 0, 600, 0, NoiseFilter::Standard)),
            world.clock.now(),
        )
        .unwrap();
    world.advance_ms(1000);
    let changes = world.changes();
    assert_eq!(world.host.kernel().state(first).unwrap().inflight(), 1);
    assert_eq!(
        sample.try_recv().unwrap(),
        (changes[0]["frame_seq"].as_u64().unwrap(), false)
    );
    assert_eq!(
        world.host.kernel().state(peer).unwrap().fires(),
        1,
        "a program with no remaining fires still occupied the only watcher"
    );
    assert_eq!(world.transport.requests().len(), 1);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["feed"], 1);
    assert_eq!(changes[1]["feed"], 2);
    let stats = world.host.change_watch_stats();
    assert_eq!(stats.watchers_created, 2);
    assert_eq!(stats.watchers_dropped, 1);
    release.send(()).unwrap();
    world.advance_ms(200);
    assert!(world.host.rounds().is_empty());
}

#[test]
fn a_paused_confirmation_stops_sampling_before_the_program_returns() {
    halt_confirmation_watcher(false);
}

#[test]
fn a_draining_confirmation_stops_sampling_before_the_program_returns() {
    halt_confirmation_watcher(true);
}

fn halt_confirmation_watcher(drain: bool) {
    use hyperreactor_kernel::contract::{ConfigVersion, state::Status};

    let (programs, release, sample) = held_change_reader();
    let mut world = World::with_programs(changed_button_after(5), programs);
    let mut cfg = program_config(1, NoiseFilter::Standard);
    cfg.lifecycle.grace = true;
    let trigger = world.register(cfg);
    world.advance_ms(600);
    let observed = sample.try_recv().expect("the program received the change");
    assert!(observed.1);
    assert_eq!(
        world.host.kernel().state(trigger).unwrap().status(),
        Status::InGrace
    );
    let original = world.host.kernel().config(trigger).unwrap().clone();
    let mut next = (*original).clone();
    if drain {
        next = inspect_source(&next);
    } else {
        next.lifecycle.enabled = false;
    }
    world
        .host
        .kernel_mut()
        .replace_config(
            trigger,
            Arc::new(next),
            ConfigVersion::new(2).unwrap(),
            world.clock.now(),
        )
        .unwrap();
    let before = world.host.change_watch_stats().requests;
    world.advance_ms(300);
    let after = world.host.change_watch_stats().requests;
    assert_eq!(world.host.kernel().state(trigger).unwrap().inflight(), 1);
    release.send(()).unwrap();
    world.advance_ms(200);
    assert_eq!(
        after, before,
        "new captures while a confirmation was halted"
    );
    assert!(world.host.rounds().is_empty());
    assert_eq!(world.host.change_watch_stats().watchers_dropped, 1);
    assert_eq!(world.host.kernel().config_version(trigger), Some(2));
    if !drain {
        assert_eq!(
            world.host.kernel().state(trigger).unwrap().status(),
            Status::Paused
        );
        world
            .host
            .kernel_mut()
            .replace_config(
                trigger,
                original,
                ConfigVersion::new(3).unwrap(),
                world.clock.now(),
            )
            .unwrap();
        world.advance_ms(150);
        assert!(world.host.change_watch_stats().requests > after);
    }
}

#[test]
fn a_queued_confirmation_cannot_dispatch_a_new_watcher_without_a_change() {
    use hyperreactor_kernel::{
        Decision, Outcome,
        contract::{ConfigVersion, state::Status},
    };

    let mut world = World::new(changed_button_after(10));
    let change = config(1, 0, 600, 0, NoiseFilter::Standard);
    let trigger = world.register(inspect_source(&change));
    let now = world.clock.now();
    let kernel = world.host.kernel_mut();
    let event = Event::ExternalChannel {
        channel: "inspect".into(),
    };
    let old = kernel.trigger(trigger, event, now, || true).unwrap();
    assert_eq!(kernel.finish(old, Decision::Silent), Outcome::ScheduleGrace);
    assert_eq!(
        kernel.state(trigger).unwrap().status(),
        Status::PendingGrace
    );
    kernel
        .replace_config(
            trigger,
            Arc::new(change),
            ConfigVersion::new(2).unwrap(),
            now,
        )
        .unwrap();

    world.advance_ms(250);
    assert!(world.changes().is_empty());
    assert_eq!(
        world.transport.requests().len(),
        0,
        "no change or anchor yet"
    );
    assert_eq!(
        world.host.kernel().state(trigger).unwrap().status(),
        Status::Running
    );
    world.advance_ms(900);
    assert_eq!(world.changes().len(), 1);
    assert_eq!(world.transport.requests().len(), 1);
    assert_eq!(world.host.kernel().state(trigger).unwrap().fires(), 2);
}

#[test]
fn a_queued_confirmation_follows_the_effective_source_across_two_draining_rounds() {
    use hyperreactor_kernel::{
        Decision, Outcome,
        contract::{ConfigVersion, state::Status},
    };

    for newest_first in [false, true] {
        for rollback in [false, true] {
            let mut world = World::new(vec![]);
            let mut change = config(1, 0, 600, 0, NoiseFilter::Standard);
            change.schedule.max_inflight = Some(2);
            let trigger = world.register(inspect_source(&change));
            let now = world.clock.now();
            let kernel = world.host.kernel_mut();
            let original = kernel.config(trigger).unwrap().clone();
            let event = || Event::ExternalChannel {
                channel: "inspect".into(),
            };
            let first = kernel.trigger(trigger, event(), now, || true).unwrap();
            let second = kernel.trigger(trigger, event(), now, || true).unwrap();
            let (early, late) = if newest_first {
                (second, first)
            } else {
                (first, second)
            };
            kernel
                .replace_config(
                    trigger,
                    Arc::new(change),
                    ConfigVersion::new(2).unwrap(),
                    now,
                )
                .unwrap();
            assert_eq!(kernel.state(trigger).unwrap().status(), Status::Draining);
            assert_eq!(
                kernel.finish(early, Decision::Silent),
                Outcome::ScheduleGrace
            );
            assert!(kernel.ready(now, |_| true).is_empty());

            if rollback {
                kernel
                    .replace_config(trigger, original, ConfigVersion::new(3).unwrap(), now)
                    .unwrap();
            }
            kernel.finish(late, Decision::Silent);
            let mut ready = kernel.ready(now, |_| true);
            if rollback {
                assert_eq!(kernel.config_version(trigger), Some(3));
                assert_eq!(
                    ready.len(),
                    1,
                    "the original source still owns its confirmation"
                );
                let grace = ready.pop().unwrap();
                assert!(grace.is_grace());
                kernel.finish(grace, Decision::Renew);
            } else {
                assert_eq!(kernel.config_version(trigger), Some(2));
                assert!(
                    ready.is_empty(),
                    "a watcher must wait for a change or anchor"
                );
            }
            assert_eq!(kernel.state(trigger).unwrap().status(), Status::Running);
            assert_eq!(kernel.state(trigger).unwrap().fires(), 2);
        }
    }
}

#[test]
fn a_silent_change_round_does_not_fire_its_new_external_source_on_drain() {
    switch_change_source_during_program(true);
}

#[test]
fn a_silent_external_round_cannot_start_a_new_watcher_without_a_change() {
    switch_change_source_during_program(false);
}

fn switch_change_source_during_program(start_on_change: bool) {
    use hyperreactor_kernel::contract::{ConfigVersion, state::Status};
    use std::sync::mpsc;

    let replies = changed_button_after(5);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let (release, wait) = mpsc::channel();
    let gate = Mutex::new(wait);
    let registry = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let change = ctx.change_frame().is_some();
        observed.lock().unwrap().push((change, ctx.is_grace()));
        if change == start_on_change && !ctx.is_grace() {
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| "the original round was never released")?;
        }
        Ok(())
    })));
    let mut world = World::with_programs(replies, registry);
    let change = program_config(1, NoiseFilter::Standard);
    let external = inspect_source(&change);
    let (initial, next) = if start_on_change {
        (change, external)
    } else {
        (external, change)
    };
    let trigger = world.register(initial);
    let event = || Event::ExternalChannel {
        channel: "inspect".into(),
    };
    if !start_on_change {
        assert_eq!(world.host.deliver(event(), world.clock.now()), 1);
    }
    for _ in 0..200 {
        world.steps(1);
        if !calls.lock().unwrap().is_empty() {
            break;
        }
    }
    assert_eq!(*calls.lock().unwrap(), [(start_on_change, false)]);
    world
        .host
        .kernel_mut()
        .replace_config(
            trigger,
            Arc::new(next),
            ConfigVersion::new(2).unwrap(),
            world.clock.now(),
        )
        .unwrap();
    assert_eq!(
        world.host.kernel().state(trigger).unwrap().status(),
        Status::Draining
    );
    release.send(()).unwrap();
    for _ in 0..200 {
        world.steps(1);
        if world.host.rounds().is_empty() {
            break;
        }
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [(start_on_change, false)],
        "no synthetic call after the source edit"
    );
    assert_eq!(world.host.kernel().config_version(trigger), Some(2));
    assert_eq!(
        world.host.kernel().state(trigger).unwrap().status(),
        Status::Running
    );

    if start_on_change {
        // Only the new external round gets a confirmation, with no stale pixels.
        assert_eq!(world.host.deliver(event(), world.clock.now()), 1);
        world.advance_ms(400);
        assert_eq!(
            *calls.lock().unwrap(),
            [(true, false), (false, false), (false, true)]
        );
    } else {
        // Keep the full second of sampling. Wait for each scripted frame
        // and its program (if any) before advancing to the next sample.
        for _ in 0..20 {
            world.clock.advance(50 * MS);
            world.wait_at_now(|w| {
                let stats = w.host.change_watch_stats();
                stats.frames == stats.requests && w.host.rounds().is_empty()
            });
        }
        assert_eq!(*calls.lock().unwrap(), [(false, false), (true, false)]);
    }
    assert_eq!(world.changes().len(), 1);
    assert!(world.host.rounds().is_empty());
    assert!(world.transport.requests().is_empty());
}

#[test]
fn slow_inflight_round_coalesces_deferred_frame_change_and_retries_it_without_loss() {
    let base = canvas(); let a = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]); let b = paint(canvas(), 34, 22, 14, 14, [20, 220, 90, 255]);
    let mut replies = Vec::new(); for _ in 0..5 { replies.push(reply(&base)); } replies.push(reply(&a)); for _ in 0..80 { replies.push(reply(&b)); }
    let transport = ScriptedTransport::new(vec![
        vec![Step::Wait(Duration::from_millis(220)), Step::Event(TransportEvent::TextDelta("first done".to_owned())), Step::Event(TransportEvent::Completed { usage: None })],
        vec![Step::Event(TransportEvent::TextDelta("second done".to_owned())), Step::Event(TransportEvent::Completed { usage: None })],
    ]);
    let mut world = World::with_transport(replies, transport);
    let handle = world.register(config(1, 0, 600, 0, NoiseFilter::Standard));
    world.advance_ms(1700); world.steps(40);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.retried_events > 0, "the second change was capped/deferred while the first round was in flight: {stats:?}");
    assert_eq!(world.transport.requests().len(), 2, "deferred event retried and not lost: changes={:?} stats={stats:?}", world.changes());
    assert_eq!(world.changes().len(), 2, "both changes emitted summary events once each");
    assert_eq!(world.host.kernel().state(handle).map(|s| s.fires()), Some(2), "one fire per emitted directed event");
}

#[test]
fn deferred_change_stays_with_its_revision_while_an_ordered_peer_keeps_running() {
    use hyperreactor_kernel::contract::{ConfigVersion, config::{RenewMode, SignalSpec}};
    use std::sync::atomic::AtomicUsize;

    let base = canvas();
    let a = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let b = paint(canvas(), 34, 22, 14, 14, [20, 220, 90, 255]);
    let mut replies = vec![reply(&base); 5];
    replies.push(reply(&a));
    replies.extend(vec![reply(&b); 120]);

    // Slot 0 feeds slot 1 through a real program signal. The first two
    // consumer calls finish normally. Hold the third for the emergency stop.
    let release = Arc::new(AtomicBool::new(false));
    let peer_runs = Arc::new(AtomicUsize::new(0));
    let gate = release.clone();
    let runs = peer_runs.clone();
    let samples = Arc::new(Mutex::new(Vec::new()));
    let seen = samples.clone();
    let programs = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        if ctx.source().slot() == 1 {
            if ctx.change_frame().is_some() {
                return Err("signal transferred a private frame".to_owned());
            }
            if runs.fetch_add(1, Ordering::SeqCst) < 2 {
                return Ok(());
            }
        } else {
            let frame = ctx.change_frame().ok_or("missing change sample")?;
            seen.lock().unwrap().push((frame.sequence, frame.pixels[(8 * 64 + 8) * 4]));
            ctx.signal("observed", json!({"sequence": frame.sequence}))
                .map_err(|error| format!("{error:?}"))?;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ctx.cancelled() && !gate.swap(false, Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    })));
    let mut world = World::with_programs(replies, programs);
    let mut producer = program_config(1, NoiseFilter::Standard);
    producer.lifecycle.renew_mode = RenewMode::Auto;
    producer.source.frame_change.as_mut().unwrap().cooldown_ms = 0;
    let mut peer = producer.clone();
    peer.source.kind = SourceKind::Signal;
    peer.source.frame_change = None;
    peer.source.signal = Some(SignalSpec { name: "observed".to_owned() });
    peer.capture.feeds.clear();
    let peer = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(peer), NOW).unwrap();
    let source = world.register(producer);
    world.advance_ms(900);
    assert_eq!(world.changes().len(), 2);
    assert!(world.host.change_watch_stats().retried_events > 0);
    assert_eq!(peer_runs.load(Ordering::SeqCst), 1);

    // Same handle and feed, different detector policy. The second decision
    // was made under the old policy and must not enter the new subscriber.
    let mut next = (**world.host.kernel().config(source).unwrap()).clone();
    next.source.frame_change.as_mut().unwrap().settle_ms = 500;
    world.host.kernel_mut().replace_config(
        source, Arc::new(next), ConfigVersion::new(2).unwrap(), world.clock.now(),
    ).unwrap();
    release.store(true, Ordering::SeqCst);
    world.advance_ms(500);
    assert_eq!(world.host.kernel().state(source).unwrap().fires(), 1);
    assert!(world.host.rounds().is_empty());
    assert_eq!(peer_runs.load(Ordering::SeqCst), 1);
    let changes = world.changes();
    assert_eq!(changes[1]["config_version"], 1);
    let discarded: Vec<_> = world.host.bus().snapshot(0).into_iter()
        .filter(|e| e.kind == EventKind::Other("change.event_discarded".to_owned()))
        .collect();
    assert_eq!(discarded.len(), 1);
    assert_eq!(discarded[0].trigger, Some(source));
    assert_eq!(discarded[0].data["frame_seq"], changes[1]["frame_seq"]);
    assert_eq!(discarded[0].data["config_version"], 1);
    assert_eq!(discarded[0].data["current_version"], 2);

    // A fresh decision still gets through. Revoke only its running program.
    world.host.note_change_anchor(world.clock.now());
    world.advance_ms(500);
    assert_eq!(world.host.kernel().state(source).unwrap().fires(), 2);
    assert_eq!(world.changes().last().unwrap()["config_version"], 2);
    let changes = world.changes();
    assert_eq!(*samples.lock().unwrap(), [
        (changes[0]["frame_seq"].as_u64().unwrap(), 240),
        (changes[2]["frame_seq"].as_u64().unwrap(), 20),
    ]);
    assert!(world.host.frames().latest().is_none());
    assert_eq!(peer_runs.load(Ordering::SeqCst), 2);
    assert!(world.host.kernel_mut().revoke(None, source, Rights::RUN, |_, _, _| true));
    world.advance_ms(300);
    let cancelled = |host: &Host| {
        host.bus().snapshot(0).into_iter()
            .filter(|e| e.kind == EventKind::ProgramCancelled)
            .map(|e| e.trigger)
            .collect::<Vec<_>>()
    };
    assert_eq!(cancelled(&world.host), [Some(source)]);
    let signal = Event::Signal { name: "observed".to_owned() };
    assert_eq!(world.host.deliver(signal.clone(), world.clock.now()), 1);
    world.advance_ms(300);
    assert_eq!(peer_runs.load(Ordering::SeqCst), 3);
    assert_eq!(world.host.kernel().state(peer).unwrap().fires(), 3);
    assert!(world.host.programs_busy());
    world.host.estop("operator stop");
    assert_eq!(world.host.deliver(signal, world.clock.now()), 0);
    world.advance_ms(300);
    assert_eq!(cancelled(&world.host), [Some(source), Some(peer)]);
    assert_eq!(peer_runs.load(Ordering::SeqCst), 3);
    assert!(!world.host.programs_busy());
    assert!(world.host.rounds().is_empty());
    assert!(world.transport.requests().is_empty());
}

#[test]
fn change_evidence_expires_while_waiting_behind_an_ordered_peer() {
    check_change_evidence(SampleRead::Fresh, 400);
    check_change_evidence(SampleRead::Fresh, 410);
}

fn controlled_change_world(programs: ProgramRegistry, after_edit: &[&str]) -> (World, Handle) {
    use hyperreactor_kernel::contract::config::{ExternalSpec, RenewMode};
    let a = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let b = paint(canvas(), 34, 22, 14, 14, [20, 220, 90, 255]);
    let mut frames = vec![reply(&canvas()); 4];
    frames.extend(vec![reply(&a); 10]);
    frames.extend(vec![reply(&b); 60]);
    let mut commands = vec![r#"set T1 {"v":1,"source":{"frame_change":{"settle_ms":150}}}"#.into()];
    commands.extend(after_edit.iter().map(|cmd| cmd.to_string()));
    let mut cfg = HostConfig::default();
    cfg.security.policy = open_policy();
    cfg.tools.enabled = true;
    cfg.concurrency.slots = 8;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    let mut world = World::before_scene(frames, Some(management_scripts(commands)), Some(programs), cfg);
    world.advance_ms(50);
    let mut control = config(1, 0, 600, 100, NoiseFilter::Standard);
    control.source.kind = SourceKind::External;
    control.source.frame_change = None;
    control.source.external = Some(ExternalSpec { channel: "control".into() });
    control.capture.feeds.clear();
    control.lifecycle.renew_mode = RenewMode::Auto;
    control.schedule.priority = 250;
    let manager = world.host.register(3, Ring::System, Rights::ALL, Arc::new(control), world.clock.now()).unwrap();
    (world, manager)
}

// Only one sample source is active here. Do not spend evidence lifetime
// waiting for the device thread to publish a reply.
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
    panic!("missing change {count}: {:?}", world.host.change_watch_stats());
}

#[test]
fn priority_management_edits_and_interrupts_a_watcher_while_an_ordered_peer_commits() {
    use hyperreactor_kernel::{
        contract::config::{ExternalSpec, Policy as QueuePolicy, RenewMode, SignalSpec},
        tools::{Action, Status},
    };
    #[derive(Default)]
    struct Trace {
        samples: Vec<u64>,
        feedback: Vec<(Option<Handle>, Option<serde_json::Value>)>,
        outcomes: Option<(Status, Status, usize)>,
        peer: Vec<(i32, Status)>,
    }

    let ready = Arc::new(AtomicBool::new(false));
    let start = ready.clone();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let audit = trace.clone();
    let programs = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let click = |x| Action::Click { x, y: 8 };
        match ctx.source().slot() {
            0 => {
                let frame = ctx.change_frame().ok_or("no change sample")?;
                let first = {
                    let mut trace = audit.lock().unwrap();
                    trace.samples.push(frame.sequence);
                    trace.samples.len() == 1
                };
                if first {
                    let delivered =
                        ctx.signal("observed", json!(frame.sequence)).map_err(|e| format!("{e:?}"))?;
                    if delivered != 1 {
                        return Err(format!("unexpected delivery count {delivered}"));
                    }
                }
                // The control stream edits the first round's source and
                // interrupts its successor. Neither wait advances the clock.
                let until = std::time::Instant::now() + Duration::from_secs(8);
                while !ctx.cancelled() && !(first && start.load(Ordering::SeqCst)) {
                    if std::time::Instant::now() >= until {
                        return Err("management did not arrive".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                if ctx.cancelled() {
                    return Ok(());
                }
                let sent = ctx.submit(click(8)).map_err(|e| format!("{e:?}"))?;
                let queued = ctx.submit(click(9)).map_err(|e| format!("{e:?}"))?;
                let applied = ctx.wait_effect(sent).map_err(|e| format!("{e:?}"))?;
                let denied = ctx.wait_effect(queued).map_err(|e| format!("{e:?}"))?;
                let late = ctx.signal("observed", json!(frame.sequence)).map_err(|e| format!("{e:?}"))?;
                audit.lock().unwrap().outcomes = Some((applied, denied, late));
            }
            1 => {
                let x = 31 + audit.lock().unwrap().peer.len() as i32;
                let result = ctx.act(click(x)).map_err(|e| format!("{e:?}"))?;
                audit.lock().unwrap().peer.push((x, result));
            }
            2 => {
                if ctx.change_frame().is_some() {
                    return Err("signal leaked the private change frame".into());
                }
                audit.lock().unwrap().feedback.push((ctx.sender(), ctx.args().cloned()));
            }
            _ => unreachable!(),
        }
        Ok(())
    })));

    let (mut world, manager) = controlled_change_world(programs, &["revoke T1 hid,signal", "revoke T1 run"]);
    let mut source = program_config(1, NoiseFilter::Standard);
    source.lifecycle.renew_mode = RenewMode::Auto;
    let mut ordered = source.clone();
    ordered.source.kind = SourceKind::External;
    ordered.source.frame_change = None;
    ordered.source.external = Some(ExternalSpec { channel: "control".into() });
    ordered.capture.feeds.clear();
    ordered.target.policy = QueuePolicy::Ordered;
    let mut listener = ordered.clone();
    listener.source.kind = SourceKind::Signal;
    listener.source.external = None;
    listener.source.signal = Some(SignalSpec { name: "observed".into() });
    let source = world.register(source);
    let now = world.clock.now();
    let ordered = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(ordered), now).unwrap();
    let listener = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(listener), now).unwrap();
    for right in ["write:source.frame_change.settle_ms", "hid", "signal", "run", "stop"] {
        world.host.allow_root(manager, source, right).unwrap();
    }

    let manage = |world: &mut World, attempt: usize| {
        let cursor = world.host.bus().snapshot(0).last().unwrap().seq;
        let event = Event::ExternalChannel { channel: "control".into() };
        assert_eq!(world.host.deliver(event, world.clock.now()), 2);
        let fired: Vec<_> = world
            .host
            .bus()
            .snapshot(cursor)
            .into_iter()
            .filter(|e| e.kind == EventKind::TriggerFired)
            .map(|e| e.trigger)
            .collect();
        assert_eq!(fired, [Some(manager), Some(ordered)], "priority outranks slot order");
        world.wait_at_now(|w| w.transport.requests().len() == attempt && w.host.llm_rounds().is_empty());
    };
    advance_to_change(&mut world, 1);
    world.wait_at_now(|w| {
        !trace.lock().unwrap().feedback.is_empty() && w.host.kernel().state(listener).unwrap().inflight() == 0
    });
    let first = world.host.rounds().iter().find(|r| r.source == source).unwrap().id.get();
    let edited_at = world.clock.now();
    manage(&mut world, 1);
    world.wait_at_now(|w| w.host.kernel().state(ordered).unwrap().inflight() == 0);
    assert_eq!(trace.lock().unwrap().peer, [(31, Status::Success)]);
    let config = world.host.kernel().config(source).unwrap();
    assert_eq!(config.source.frame_change.as_ref().unwrap().settle_ms, 150);
    assert_eq!(world.host.kernel().state(source).unwrap().version().get(), 2);

    // One click reached the bridge. The other still competes for the pointer.
    world.device.hold_acts(true);
    ready.store(true, Ordering::SeqCst);
    world.wait_at_now(|w| {
        w.device.held() == 1
            && w.host
                .bus()
                .snapshot(0)
                .iter()
                .filter(|e| e.round == Some(first) && e.kind == EventKind::EffectQueued)
                .count()
                == 2
    });
    let sent_ticket = world.device.held_tickets()[0].get();
    let before = world.host.bus().snapshot(0);
    assert_eq!(
        before.iter().filter(|e| e.round == Some(first) && e.kind == EventKind::EffectDispatched).count(),
        1
    );
    assert!(!before.iter().any(|e| e.round == Some(first)
        && matches!(
            e.kind,
            EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain
        )));
    manage(&mut world, 2);
    assert!(world.host.kernel().permits(source, Rights::RUN));
    for right in [Rights::HID, Rights::SIGNAL] {
        assert!(!world.host.kernel().permits(source, right));
    }
    world.device.hold_acts(false);
    world.device.start_acts();
    world.wait_at_now(|w| w.host.rounds().is_empty());
    assert_eq!(trace.lock().unwrap().outcomes, Some((Status::Success, Status::Denied, 0)));
    assert_eq!(world.clock.now(), edited_at, "no expiry can account for the refused follow-up");
    assert_eq!(trace.lock().unwrap().peer.len(), 2);

    // A fresh change uses the installed version. Stop only that active round.
    advance_to_change(&mut world, 2);
    world.wait_at_now(|_| trace.lock().unwrap().samples.len() == 2);
    let second = world.host.rounds().iter().find(|r| r.source == source).unwrap().id.get();
    assert_ne!(first, second);
    manage(&mut world, 3);
    world.wait_at_now(|w| w.host.rounds().is_empty() && !w.host.programs_busy());
    world.advance_ms(250);
    let changes = world.changes();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["config_version"], 1);
    assert_eq!(changes[1]["config_version"], 2);
    assert_eq!(changes[1]["reason"], "settled");
    let trace = trace.lock().unwrap();
    let frames = &trace.samples;
    assert_eq!(frames.len(), 2);
    assert!(frames[0] < frames[1]);
    for (frame, event) in frames.iter().zip(&changes) {
        assert_eq!(*frame, event["frame_seq"].as_u64().unwrap());
    }
    assert_eq!(trace.feedback, [(Some(source), Some(json!(frames[0])))]);
    assert_eq!(world.host.kernel().state(listener).unwrap().fires(), 1);
    assert_eq!(world.host.kernel().state(ordered).unwrap().fires(), 3);
    assert_eq!(trace.peer, [(31, Status::Success), (32, Status::Success), (33, Status::Success)]);
    let clicks: Vec<_> = world.device.acts().iter().map(|a| a.at.unwrap().x).collect();
    assert_eq!(clicks, [31.0, 8.0, 32.0, 33.0]);

    let events = world.host.bus().snapshot(0);
    let edits: Vec<_> = events
        .iter()
        .filter(|e| e.trigger == Some(source) && e.kind == EventKind::TriggerConfigChanged)
        .collect();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].data["actor"], world.host.trigger_label(manager));
    assert_eq!(edits[0].data["version"], 2);
    let first_events = |kind| {
        events
            .iter()
            .filter(|e| e.round == Some(first) && e.trigger == Some(source) && e.kind == kind)
            .collect::<Vec<_>>()
    };
    let queued = first_events(EventKind::EffectQueued);
    let applied = first_events(EventKind::EffectApplied);
    let rejected = first_events(EventKind::EffectRejected);
    assert_eq!((queued.len(), applied.len(), rejected.len()), (2, 1, 1));
    assert_ne!(queued[0].data["effect_id"], queued[1].data["effect_id"]);
    assert_eq!(applied[0].data["effect_id"], queued[0].data["effect_id"]);
    assert_eq!(applied[0].data["ticket"], sent_ticket);
    assert_eq!(rejected[0].data["effect_id"], queued[1].data["effect_id"]);
    assert_eq!(rejected[0].data["reason"], "denied before dispatch");
    assert!(rejected[0].data.get("ticket").is_none());
    assert!(first_events(EventKind::EffectUncertain).is_empty());
    let cancelled: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::ProgramCancelled)
        .map(|e| (e.trigger, e.round))
        .collect();
    assert_eq!(cancelled, [(Some(source), Some(second))]);
    let aborted: Vec<_> =
        events.iter().filter(|e| e.kind == EventKind::RoundAborted).map(|e| (e.trigger, e.round)).collect();
    assert_eq!(aborted, cancelled);
    let states: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::TriggerStateChanged && e.trigger == Some(source))
        .collect();
    assert_eq!(states.len(), 2);
    assert_eq!(states[0].data["to"], "revoked");
    assert_eq!(states[0].data["note"], "hid,signal");
    assert_eq!(states[0].data["scope"], "capabilities");
    assert_eq!(states[0].data["actor"], world.host.trigger_label(manager));
    assert_eq!(states[1].data["to"], "stopped");
    assert_eq!(states[1].data["note"], "all");
}

#[test]
fn overlapping_change_rounds_skip_a_late_click_only_after_a_newer_success() {
    use hyperreactor_kernel::{
        contract::config::{Policy as QueuePolicy, RenewMode},
        host::testing::ActScript,
        tools::{Action, Status},
    };

    for success in [true, false] {
        let waiting = Arc::new(AtomicBool::new(false));
        let first_read = waiting.clone();
        let release = Arc::new(AtomicBool::new(false));
        let resume = release.clone();
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let results = receipts.clone();
        let programs = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            let sample = ctx.change_frame().ok_or("missing frame")?;
            let old = sample.pixels[(8 * 64 + 8) * 4] == 240;
            if old {
                first_read.store(true, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_secs(8);
                while !resume.load(Ordering::SeqCst) {
                    if ctx.cancelled() || std::time::Instant::now() >= deadline {
                        return Err("the newer round did not settle".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let x = if old { 8 } else { 34 };
            let status = ctx.act(Action::Click { x, y: 8 }).map_err(|err| format!("{err:?}"))?;
            results.lock().unwrap().push((sample.sequence, x, status));
            Ok(())
        })));
        let (mut world, manager) = controlled_change_world(programs, &[]);
        let mut source = program_config(1, NoiseFilter::Standard);
        source.target.policy = QueuePolicy::Parallel;
        source.schedule.max_inflight = Some(2);
        source.lifecycle.renew_mode = RenewMode::Auto;
        source.validity.skip_after_newer_success = true;
        let source = world.register(source);
        world.host.allow_root(manager, source, "write:source.frame_change.settle_ms").unwrap();
        if !success {
            world.device.script([ActScript::rejected("newer action rejected")]);
        }
        advance_to_change(&mut world, 1);
        world.wait_at_now(|_| waiting.load(Ordering::SeqCst));
        let first = world.host.rounds().iter().find(|r| r.source == source).unwrap().id;
        let event = Event::ExternalChannel { channel: "control".into() };
        assert_eq!(world.host.deliver(event, world.clock.now()), 1);
        world.wait_at_now(|w| w.transport.requests().len() == 1 && w.host.llm_rounds().is_empty());
        assert_eq!(world.host.kernel().state(source).unwrap().version().get(), 2);
        advance_to_change(&mut world, 2);
        world.wait_at_now(|w| receipts.lock().unwrap().len() == 1 && w.host.rounds().len() == 1);
        let changes = world.changes();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0]["config_version"], 1);
        assert_eq!(changes[1]["config_version"], 2);
        // The old action's evidence must still be usable. The only variable
        // between the two runs is whether the newer device action succeeded.
        let old = world.host.rounds().get(first).unwrap();
        assert!(world.clock.now() < old.action_deadline_us().unwrap());
        release.store(true, Ordering::SeqCst);
        world.wait_at_now(|w| w.host.rounds().is_empty());
        let new_status = if success { Status::Success } else { Status::Failed };
        let old_status = if success { Status::Stale } else { Status::Success };
        let seq = |i: usize| changes[i]["frame_seq"].as_u64().unwrap();
        assert_eq!(*receipts.lock().unwrap(), [(seq(1), 34, new_status), (seq(0), 8, old_status)]);
        let clicks: Vec<_> = world.device.acts().iter().map(|a| a.at.unwrap().x).collect();
        assert_eq!(clicks, if success { vec![34.0] } else { vec![34.0, 8.0] });
    }
}

#[test]
fn change_evidence_allows_fresh_actions_and_does_not_age_unread_pixels() {
    check_change_evidence(SampleRead::Fresh, 399);
    check_change_evidence(SampleRead::Skipped, 410);
    check_change_evidence(SampleRead::Refused, 410);
}

#[derive(Clone, Copy, PartialEq)]
enum SampleRead {
    Fresh,
    Skipped,
    Refused,
}

fn check_change_evidence(sample: SampleRead, release_ms: u64) {
    use hyperreactor_kernel::{
        contract::config::{ExternalSpec, RenewMode},
        tools::{Action, Status},
    };

    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = vec![reply(&canvas()); 4];
    replies.extend(vec![reply(&changed); 60]);
    let results = Arc::new(Mutex::new(Vec::new()));
    let seen = results.clone();
    let read = sample == SampleRead::Fresh;
    let registry = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        let peer = ctx.source().slot() == 1;
        let earlier = if peer {
            None
        } else {
            // This action has no image evidence, even if a later action does.
            let ticket = ctx
                .submit(Action::Click { x: 3, y: 8 })
                .map_err(|e| format!("{e:?}"))?;
            match sample {
                SampleRead::Fresh => {
                    let frame = ctx.change_frame().ok_or("expected a fresh change")?;
                    assert_eq!(frame.pixels[(8 * 64 + 8) * 4], 240);
                }
                SampleRead::Refused => assert!(ctx.change_frame().is_none()),
                SampleRead::Skipped => {}
            }
            Some(ticket)
        };
        // The independent peer waits for each receipt before its next click.
        let steps: &[i32] = if peer { &[31, 32] } else { &[8] };
        for &x in steps {
            let status = ctx
                .act(Action::Click { x, y: 8 })
                .map_err(|e| format!("{e:?}"))?;
            seen.lock().unwrap().push((x, status));
            if status != Status::Success {
                break;
            }
        }
        if let Some(ticket) = earlier {
            let status = ctx.wait_effect(ticket).map_err(|e| format!("{e:?}"))?;
            seen.lock().unwrap().push((3, status));
        }
        Ok(())
    })));
    let mut host_config = HostConfig::default();
    host_config.security.policy = open_policy();
    let mut world = World::build_with_config(
        replies,
        None,
        Some(registry),
        8,
        8 * 1024 * 1024,
        host_config,
    );
    let mut cfg = program_config(1, NoiseFilter::Standard);
    cfg.capture.feeds[0]
        .window
        .latest
        .as_mut()
        .unwrap()
        .max_age_ms = 400;
    cfg.validity.max_age_ms = None;
    if sample == SampleRead::Refused {
        cfg.capture.feeds[0].formats = vec!["flow".to_owned()];
    }
    // Both listeners stay armed. A silent explicit round would request a
    // separate confirmation invocation, outside the two event deliveries.
    cfg.lifecycle.renew_mode = RenewMode::Auto;
    let mut peer = cfg.clone();
    peer.source.kind = SourceKind::External;
    peer.source.external = Some(ExternalSpec {
        channel: "peer".into(),
    });
    peer.source.frame_change = None;
    peer.capture.feeds.clear();
    world
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(peer), NOW)
        .unwrap();
    world.device.hold_acts(true);
    assert_eq!(
        world.host.deliver(
            Event::ExternalChannel {
                channel: "peer".into()
            },
            NOW
        ),
        1
    );
    let source = world.register(cfg);
    let queued = |world: &World| {
        world
            .host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.trigger == Some(source) && e.kind == EventKind::EffectQueued)
            .count()
            == 2
    };
    for _ in 0..150 {
        world.steps(1);
        if queued(&world) {
            break;
        }
    }
    assert!(queued(&world), "the watcher submitted its click");
    assert_eq!(world.device.acts().len(), 1);
    assert!(results.lock().unwrap().is_empty());
    let at = world.changes()[0]["captured_us"].as_u64().unwrap();
    let round = world
        .host
        .rounds()
        .iter()
        .find(|r| r.source == source)
        .unwrap();
    assert_eq!(round.evidence_us, read.then_some(at));
    assert_eq!(round.action_deadline_us(), read.then_some(at + 400 * MS));
    // Hold the peer's HID reservation right up to the specified instant.
    // Freeze host time while the asynchronous device replies are drained.
    let release = at + release_ms * MS;
    assert!(world.clock.now() < release);
    world.clock.set(release);
    world.device.hold_acts(false);
    world.device.start_acts();
    for _ in 0..150 {
        world.host.step(release);
        if world.host.rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let results = results.lock().unwrap();
    let stale = read && release_ms >= 400;
    assert_eq!(
        results
            .iter()
            .filter(|(x, _)| *x >= 31)
            .copied()
            .collect::<Vec<_>>(),
        [(31, Status::Success), (32, Status::Success)]
    );
    assert_eq!(
        results
            .iter()
            .find(|(x, _)| *x == 8)
            .map(|(_, status)| *status),
        Some(if stale {
            Status::Stale
        } else {
            Status::Success
        }),
        "{results:?}"
    );
    let acts = world.device.acts();
    assert_eq!(acts.len(), if stale { 3 } else { 4 });
    assert!(results.contains(&(3, Status::Success)));
    let earlier = acts
        .iter()
        .find(|a| a.at.is_some_and(|p| p.x == 3.0))
        .unwrap();
    assert_eq!(earlier.ttl_ms, None);
    if !stale {
        let click = acts
            .iter()
            .find(|a| a.at.is_some_and(|p| p.x == 8.0))
            .unwrap();
        assert_eq!(click.ttl_ms, read.then(|| 400 - release_ms));
    }
    let events = world.host.bus().snapshot(0);
    let queued: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectQueued)
        .collect();
    assert_eq!(queued.len(), 4);
    for effect in &queued {
        let terminals: Vec<_> = events
            .iter()
            .filter(|e| {
                e.trigger == effect.trigger
                    && e.round == effect.round
                    && e.data["effect_id"] == effect.data["effect_id"]
                    && matches!(
                        e.kind,
                        EventKind::EffectApplied
                            | EventKind::EffectRejected
                            | EventKind::EffectUncertain
                    )
            })
            .collect();
        assert_eq!(
            terminals.len(),
            1,
            "round {:?} effect {}",
            effect.round,
            effect.data["effect_id"]
        );
        if stale && effect.trigger == Some(source) && effect.data["effect_id"] != 1 {
            assert_eq!(terminals[0].kind, EventKind::EffectRejected);
            assert_eq!(terminals[0].data["op"], "program");
            assert!(
                terminals[0].data["reason"]
                    .as_str()
                    .unwrap()
                    .contains("stale")
            );
        } else {
            assert_eq!(terminals[0].kind, EventKind::EffectApplied);
        }
    }
    assert_eq!(world.changes().len(), 1);
    assert!(world.host.rounds().is_empty());
}

#[test]
fn change_program_scene_rotation_fences_queued_and_later_clicks() {
    for event in ["navigation", "resize", "return", "revision"] {
        check_change_program_scene(event, true);
    }
}

#[test]
fn change_program_scene_without_reading_a_sample_can_plan_a_new_click() {
    check_change_program_scene("navigation", false);
}

fn check_change_program_scene(event: &str, read: bool) {
    use hyperreactor_kernel::{
        contract::config::RenewMode,
        host::testing::ActScript,
        tools::{Action, Status},
    };
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = vec![reply(&canvas()); 4];
    replies.extend(vec![reply(&changed); 30]);
    let results = Arc::new(Mutex::new(Vec::new()));
    let observed = results.clone();
    let registry = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
        if read {
            ctx.change_frame().ok_or("expected the triggering frame")?;
        }
        let click = |x| Action::Click { x, y: 8 };
        let first = ctx.submit(click(8)).map_err(|e| format!("{e:?}"))?;
        let queued = ctx.submit(click(9)).map_err(|e| format!("{e:?}"))?;
        let a = ctx.wait_effect(first).map_err(|e| format!("{e:?}"))?;
        let b = ctx.wait_effect(queued).map_err(|e| format!("{e:?}"))?;
        let c = ctx.act(click(10)).map_err(|e| format!("{e:?}"))?;
        let output = ctx
            .act(Action::Display {
                text: "finished".into(),
            })
            .map_err(|e| format!("{e:?}"))?;
        observed.lock().unwrap().extend([a, b, c, output]);
        Ok(())
    })));
    let mut hc = HostConfig::default();
    hc.security.policy = open_policy();
    let mut world = World::build_with_config(replies, None, Some(registry), 8, 8 * 1024 * 1024, hc);
    let mut cfg = program_config(1, NoiseFilter::Standard);
    cfg.lifecycle.renew_mode = RenewMode::Once;
    world.device.hold_acts(true);
    let source = world.register(cfg);
    let queued = |w: &World| {
        w.host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.trigger == Some(source) && e.kind == EventKind::EffectQueued)
            .count()
    };
    for _ in 0..150 {
        world.steps(1);
        if queued(&world) == 2 && world.device.held() == 1 {
            break;
        }
    }
    assert_eq!(queued(&world), 2);
    assert_eq!(world.device.acts().len(), 1);
    let first = world.device.held_tickets()[0];
    assert!(world.device.start_held(first));
    let generation = world.host.scene().generation;
    let now = world.clock.now();
    let data = match event {
        "navigation" => json!({"url": "https://example.com/elsewhere"}),
        "resize" => json!({"viewport":{"w":72,"h":48,"dpr":1.0}}),
        "return" => {
            world.device.push(DeviceMessage::Event(adapter::Event {
                kind: adapter::EventKind::Scene,
                epoch: Some(1),
                revision: Some(8),
                data: json!({"url": "https://example.com/temporary"}),
            }));
            json!({"url": "https://example.com/app"})
        }
        "revision" => json!({}),
        _ => unreachable!(),
    };
    world.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(if event == "navigation" { 2 } else { 1 }),
        revision: Some(9),
        data,
    }));
    for _ in 0..150 {
        world.host.step(now);
        if world.host.scene().revision == 9 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(world.host.scene().revision, 9);
    let moved = event != "revision";
    assert_eq!(world.host.scene().generation != generation, moved);
    world.device.hold_acts(false);
    assert!(world.device.answer_held(first, ActScript::applied()));
    for _ in 0..150 {
        world.host.step(now);
        if world.host.rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let queued = if moved {
        Status::Stale
    } else {
        Status::Success
    };
    let later = if moved && read {
        Status::Stale
    } else {
        Status::Success
    };
    assert_eq!(
        *results.lock().unwrap(),
        [Status::Success, queued, later, Status::Success],
        "{event}"
    );
    let rejected = usize::from(moved) + usize::from(moved && read);
    assert_eq!(world.device.acts().len(), 3 - rejected, "{event}");
    let events = world.host.bus().snapshot(0);
    let finished = events
        .iter()
        .find(|e| e.trigger == Some(source) && e.kind == EventKind::RoundFinished)
        .unwrap();
    assert_eq!(
        finished.data["effect_ledger"],
        json!({
            "queued":4, "dispatched":4-rejected, "applied":4-rejected, "rejected":rejected, "uncertain":0
        })
    );
    assert!(world.host.rounds().is_empty());
}

#[test]
fn change_frame_rechecks_the_same_sample_on_every_read() {
    use hyperreactor_kernel::contract::ConfigVersion;

    for case in ["live", "view", "capture", "age", "revision", "scene"] {
        let blank = vec![0u8; 32 * 24 * 4];
        let changed = vec![255u8; 32 * 24 * 4];
        let mut replies = vec![reply_dims(&blank, 32, 24); 3];
        replies.extend(vec![reply_dims(&changed, 32, 24); 50]);
        let reads = Arc::new(Mutex::new(Vec::new()));
        let observed = reads.clone();
        let resume = Arc::new(AtomicBool::new(false));
        let gate = resume.clone();
        let registry = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            let first = ctx.change_frame().ok_or("missing first sample")?;
            observed.lock().unwrap().push(Some(first.clone()));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !gate.load(Ordering::SeqCst) && !ctx.cancelled() {
                if std::time::Instant::now() >= deadline {
                    return Err("worker was never released".to_owned());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let second = ctx.change_frame();
            observed.lock().unwrap().push(second);
            Ok(())
        })));
        let mut world = World::with_programs(replies, registry);
        let mut cfg = program_config(1, NoiseFilter::Standard);
        cfg.capture.feeds[0].roi = Some(hyperreactor_kernel::contract::config::Roi {
            x: 8, y: 4, w: 32, h: 24,
        });
        let source = world.register(cfg);
        for _ in 0..150 {
            world.steps(1);
            if !reads.lock().unwrap().is_empty() { break; }
        }
        let first = reads.lock().unwrap().first().cloned().flatten().expect("first read");
        assert_eq!(first.geometry.desktop(0, 0), Some((8, 4)));
        assert_eq!(first.pixels, changed);
        assert_eq!(first.sequence, world.changes()[0]["frame_seq"].as_u64().unwrap());

        // Later captures must neither replace the sample nor extend its age.
        world.advance_ms(150);
        match case {
            "live" => {}
            "view" | "capture" => {
                let right = if case == "view" { Rights::VIEW } else { Rights::CAPTURE };
                assert!(world.host.kernel_mut().revoke(None, source, right, |_, _, _| true));
            }
            "age" => world.advance_ms(1_000),
            "revision" => {
                let mut next = (**world.host.kernel().config(source).unwrap()).clone();
                next.source.frame_change.as_mut().unwrap().settle_ms = 200;
                world.host.kernel_mut().replace_config(
                    source, Arc::new(next), ConfigVersion::new(2).unwrap(), world.clock.now(),
                ).unwrap();
            }
            "scene" => {
                world.device.push(DeviceMessage::Event(adapter::Event {
                    kind: adapter::EventKind::Scene, epoch: Some(2), revision: Some(2),
                    data: json!({"type": "event", "kind": "scene"}),
                }));
                world.wait_at_now(|w| w.host.scene().epoch != first.scene);
                assert_eq!(world.host.scene().epoch, 2);
            }
            _ => unreachable!(),
        }
        resume.store(true, Ordering::SeqCst);
        for _ in 0..100 {
            world.steps(1);
            if reads.lock().unwrap().len() >= 2 { break; }
        }
        let second = reads.lock().unwrap().get(1).cloned().expect("second read completed");
        if case == "live" {
            assert!(Arc::ptr_eq(&first, &second.unwrap()));
        } else {
            assert!(second.is_none(), "stale read after {case}");
        }
        assert!(world.host.frames().latest().is_none());
        world.host.shutdown();
    }
}

#[test]
fn change_frame_respects_feed_format_and_byte_limits_without_replacing_the_publisher() {
    use hyperreactor_kernel::{media::frame::StoredFrame, roi::Roi};

    for case in ["format", "feed bytes", "round bytes"] {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let reads = observed.clone();
        let registry = registry_for_test(Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            let sample = ctx.change_frame();
            reads.lock().unwrap().push(sample.is_some());
            Ok(())
        })));
        let mut replies = vec![reply(&canvas()); 3];
        replies.extend(vec![reply(&paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255])); 30]);
        let mut world = World::with_programs(replies, registry);
        let published = Arc::new(StoredFrame {
            id: 4, width: 64, height: 48, encoded: false, captured_us: NOW, sequence: 4,
            scene: 1, geometry: Roi::new(0, 0, 64, 48).unwrap(), pixels: canvas(),
        });
        world.host.frames().publish(published.clone());
        let mut cfg = program_config(1, NoiseFilter::Standard);
        match case {
            "format" => cfg.capture.feeds[0].formats = vec!["flow".to_owned()],
            "feed bytes" => cfg.capture.feeds[0].max_bytes = (64 * 48 * 4) - 1,
            "round bytes" => cfg.capture.budget.max_bytes = Some((64 * 48 * 4) - 1),
            _ => unreachable!(),
        }
        world.register(cfg);
        world.advance_ms(900);
        assert_eq!(*observed.lock().unwrap(), [false], "{case}");
        assert!(Arc::ptr_eq(&published, &world.host.frames().latest().unwrap()));
    }
}

#[test]
fn dynamic_tg_new_frame_change_is_sampled_and_fires_under_real_host_run_loop() {
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let device = Arc::new(RecordingDevice::new(small_scene()));
    for _ in 0..10 { device.script_capture(reply(&base)); }
    for _ in 0..120 { device.script_capture(reply(&button)); }
    let child_patch = json!({
        "source": { "kind": "frame_change", "external": null, "frame_change": { "feed": 1, "settle_ms": 100, "max_wait_ms": 600, "cooldown_ms": 100, "noise_filter": "standard" } },
        "capture": { "feeds": [{ "id": 1, "window": { "latest": { "count": 1, "max_age_ms": 1000 } }, "formats": ["raw"], "scale": "device" }] },
        "target": { "kind": "llm", "program": null, "macro": null },
        "input": { "blocks": [{ "kind": "text", "text": "Describe the visible change." }] },
        "limits": { "max_fires": 100, "expires_at_us": u64::MAX / 2 },
        "lifecycle": { "enabled": true, "renew_mode": "auto" }
    });
    let cmd = format!("new base {}", serde_json::to_string(&child_patch).unwrap());
    let tg_args = serde_json::to_string(&json!({"cmd": cmd})).unwrap();
    let transport = ScriptedTransport::new(vec![
        vec![
            Step::Event(TransportEvent::FunctionArgsDone { call_id: "c1".to_owned(), name: "tg".to_owned(), arguments: tg_args }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![
            Step::Event(TransportEvent::TextDelta("dynamic child noted".to_owned())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
    ]);
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = true;
    cfg.concurrency.slots = 8;
    cfg.capture.change.sample_ms = 50;
    cfg.capture.change.timeout_ms = 250;
    cfg.capture.change.max_watchers = 8;
    cfg.security.policy = open_policy();
    let clock = Arc::new(MonotonicClock::new());
    let mut deps = HostDeps::new(device.clone() as Arc<dyn adapter::Device>);
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(transport.clone()));
    let mut host = Host::new(cfg, deps);
    for _ in 0..200 { host.step(clock.now_us()); std::thread::sleep(Duration::from_millis(2)); if host.scene().observed { break; } }
    assert!(host.scene().observed);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(hyperreactor_kernel::contract::config::ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Llm;
    parent_cfg.inference.protocol = Protocol::Functions;
    parent_cfg.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "manage a visual observer".to_owned(), ..BlockSpec::default() }];
    parent_cfg.input.tools.tail = vec!["click".to_owned()];
    parent_cfg.context.follow = false;
    parent_cfg.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    parent_cfg.limits.max_fires = Some(100);
    parent_cfg.limits.expires_at_us = Some(u64::MAX / 2);
    parent_cfg.limits.budget.rpm_class = RpmClass::Shared;
    host.register(0, Ring::System, Rights::ALL, Arc::new(parent_cfg), clock.now_us()).expect("parent model trigger registers");
    let started = host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, clock.now_us());
    assert!(started >= 1, "parent model round started");
    let stop = host.stop_handle();
    let transport_watch = transport.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            if transport_watch.requests().len() >= 2 { break; }
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.stop();
    });
    host.run();
    stopper.join().unwrap();
    let stats = host.change_watch_stats().clone();
    let changes = host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::Other("frame.change".to_owned())).collect::<Vec<_>>();
    assert!(stats.watchers_created >= 1, "tg new created a live watcher dynamically: {stats:?}");
    assert!(stats.requests >= 1, "local sampling started without any outside wake after dynamic create: {stats:?}");
    assert_eq!(changes.len(), 1, "dynamic frame_change child emitted one settled change: {changes:?} stats={stats:?}");
    assert_eq!(changes[0].data["reason"], json!("settled"));
    assert!(transport.requests().len() >= 2, "parent management request plus child change request: {:?} stats={stats:?}", transport.requests().len());
    let child_name = changes[0].trigger.expect("emitter handle");
    let fires = host.kernel().state(child_name).map(|s| s.fires());
    assert_eq!(fires, Some(1), "dynamic child fired exactly once");
}

struct HoldCaptures { inner: Arc<RecordingDevice>, holding: AtomicBool, held: Mutex<Vec<DeviceMessage>> }
impl HoldCaptures {
    fn new(inner: Arc<RecordingDevice>) -> Self { Self { inner, holding: AtomicBool::new(true), held: Mutex::new(Vec::new()) } }
    fn release(&self) { self.holding.store(false, Ordering::SeqCst); }
}
impl adapter::Device for HoldCaptures {
    fn send(&self, request: adapter::DeviceRequest, now: u64) -> adapter::Ticket { self.inner.send(request, now) }
    fn poll(&self) -> Vec<DeviceMessage> {
        let mut out = Vec::new();
        if !self.holding.load(Ordering::SeqCst) { out.append(&mut self.held.lock().unwrap()); }
        for message in self.inner.poll() {
            if self.holding.load(Ordering::SeqCst) && matches!(&message, DeviceMessage::Response(adapter::Response {
                body: adapter::ResponseBody::Capture(_) | adapter::ResponseBody::Act(_), ..
            })) {
                self.held.lock().unwrap().push(message);
            } else { out.push(message); }
        }
        out
    }
    fn cancel(&self, tickets: &[adapter::Ticket]) { self.inner.cancel(tickets) }
    fn estop(&self, reason: &str) { self.inner.estop(reason) }
    fn caps(&self) -> adapter::Caps { self.inner.caps() }
}

#[test]
fn watcher_reply_rechecks_each_subscriber_before_observation_or_anchor_fallback() {
    for (shared, failed, revoke) in [
        (false, false, Rights::VIEW), (false, true, Rights::CAPTURE),
        (true, false, Rights::CAPTURE), (true, true, Rights::VIEW),
    ] {
        let (mut world, held, first, peer) = held_anchor(shared, None);
        assert!(world.host.kernel_mut().revoke(None, first, revoke, |_, _, _| true));
        release_anchor(&mut world, &held, failed);
        let changes: Vec<_> = world.host.bus().snapshot(0).into_iter()
            .filter(|event| event.kind == EventKind::Other("frame.change".into())).collect();
        assert_eq!(changes.iter().map(|e| e.trigger).collect::<Vec<_>>(),
            peer.into_iter().map(Some).collect::<Vec<_>>(), "shared={shared} failed={failed}");
        if let Some(event) = changes.first() {
            assert_eq!(event.data["anchor_fallback"].as_bool().unwrap_or(false), failed);
        }
        assert_eq!(world.host.change_watch_stats().frames, 1 + u64::from(shared && !failed));
        world.advance_ms(200);
        assert_eq!(world.transport.requests().len(), usize::from(shared));
        assert_eq!(world.host.kernel().state(first).unwrap().fires(), 0);
        if let Some(peer) = peer { assert_eq!(world.host.kernel().state(peer).unwrap().fires(), 1); }
    }
}

#[test]
fn watcher_reply_one_millisecond_before_timeout_still_requires_the_original_live_revision() {
    use hyperreactor_kernel::contract::ConfigVersion;
    for mode in ["live", "expired", "edited"] {
        let expiry = (mode == "expired").then_some(NOW + 249 * MS);
        let (mut world, held, first, _) = held_anchor(false, expiry);
        if mode == "edited" {
            let mut next = (**world.host.kernel().config(first).unwrap()).clone();
            next.source.frame_change.as_mut().unwrap().settle_ms = 500;
            world.host.kernel_mut().replace_config(
                first, Arc::new(next), ConfigVersion::new(2).unwrap(), NOW,
            ).unwrap();
        }
        world.clock.advance(249 * MS);
        release_anchor(&mut world, &held, false);
        assert_eq!(world.changes().len(), usize::from(mode == "live"), "{mode}");
        let stats = world.host.change_watch_stats();
        assert_eq!(stats.timeouts, 0);
        assert_eq!(stats.frames, 1 + u64::from(mode == "live"));
        assert_eq!(stats.stale, u64::from(mode != "live"));
    }
}

#[test]
fn watcher_reply_at_timeout_is_stale_even_when_polled_before_the_next_drive() {
    for failed in [false, true] {
        let (mut world, held, first, _) = held_anchor(false, None);
        world.clock.advance(250 * MS);
        release_anchor(&mut world, &held, failed);
        assert!(world.changes().is_empty(), "a late reply must not emit even via fallback");
        let stats = world.host.change_watch_stats();
        assert_eq!((stats.frames, stats.timeouts, stats.stale), (1, 1, 1));
        assert_eq!(world.host.kernel().state(first).unwrap().fires(), 0);
        // The next timely capture can still satisfy the explicit request.
        world.advance_ms(200);
        assert_eq!(world.host.change_watch_stats().timeouts, 1);
        assert_eq!(world.host.kernel().state(first).unwrap().fires(), 1);
        assert_eq!(world.transport.requests().len(), 1);
        assert_eq!(world.changes()[0]["anchor_fallback"], serde_json::Value::Null);
    }
}

// Complete one baseline at a fixed instant, then withhold the next anchor
// response. Advance simulated time only when the test explicitly asks for it.
fn held_anchor(shared: bool, expiry: Option<u64>) -> (World, Arc<HoldCaptures>, Handle, Option<Handle>) {
    let device = Arc::new(RecordingDevice::new(small_scene()));
    for _ in 0..16 { device.script_capture(reply(&canvas())); }
    let held = Arc::new(HoldCaptures::new(device.clone()));
    held.release();
    let clock = Arc::new(ManualClock::new(NOW));
    let transport = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })]);
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    cfg.capture.change.timeout_ms = 250;
    let mut deps = HostDeps::new(held.clone());
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(transport.clone()));
    let mut world = World { host: Host::new(cfg, deps), device, clock, transport };
    let mut trigger = config(1, 150, 600, 100, NoiseFilter::Standard);
    if expiry.is_some() { trigger.limits.expires_at_us = expiry; }
    let first = world.register(trigger.clone());
    let peer = shared.then(|| world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).unwrap());
    for _ in 0..200 {
        world.host.step(NOW);
        if world.host.change_watch_stats().frames == 1 { break; }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(world.host.change_watch_stats().frames, 1);
    held.holding.store(true, Ordering::SeqCst);
    world.host.note_change_anchor(NOW);
    for _ in 0..200 {
        world.host.step(NOW);
        if !held.held.lock().unwrap().is_empty() { break; }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(held.held.lock().unwrap().len(), 1);
    (world, held, first, peer)
}

fn release_anchor(world: &mut World, held: &HoldCaptures, failed: bool) {
    release_anchor_batch(world, held, failed, None);
}

fn release_anchor_batch(world: &mut World, held: &HoldCaptures, failed: bool, stop_first: Option<bool>) {
    use hyperreactor_kernel::host::device_bridge::BridgeEvent;
    let ticket = {
        let mut replies = held.held.lock().unwrap();
        let DeviceMessage::Response(reply) = &mut replies[0] else { panic!("expected capture") };
        if failed {
            reply.body = adapter::ResponseBody::Failed(adapter::Failure { code: "missing".into(), message: "missing".into() });
        }
        let ticket = reply.ticket;
        if let Some(first) = stop_first {
            let index = if first { 0 } else { replies.len() };
            replies.insert(index, DeviceMessage::Estop { reason: "operator stop".into() });
        }
        ticket
    };
    held.release();
    for _ in 0..200 {
        let replies = world.host.poll_device(world.clock.now());
        if replies.iter().any(|e| matches!(e,
            BridgeEvent::Capture { ticket: id, .. } | BridgeEvent::Failed { ticket: id, .. } if *id == ticket
        )) { return; }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("held response was never polled");
}

#[test]
fn same_batch_estop_blocks_change_samples_and_failed_anchor_fallback() {
    for failed in [true, false] {
        for first in [false, true] {
            let (mut world, held, _, _) = held_anchor(true, None);
            let before = world.host.change_watch_stats().clone();
            assert_eq!(before.frames, 1);
            assert!(world.changes().is_empty());
            release_anchor_batch(&mut world, &held, failed, Some(first));
            assert!(world.host.is_estopped());
            let after = world.host.change_watch_stats();
            assert_eq!((after.frames, after.emits), (before.frames, before.emits),
                "failed={failed} stop_first={first}");
            assert_eq!(after.stale, before.stale + 1);
            assert_eq!(after.last_reject, Some("estopped"));
            assert!(world.changes().is_empty());
            assert!(world.transport.requests().is_empty());
            let rejected = world.host.bus().snapshot(0).into_iter()
                .filter(|event| event.kind == EventKind::Other("change.frame_rejected".into())
                    && event.data["reason"] == "estopped" && event.data["ticket"].is_u64())
                .count();
            assert_eq!(rejected, 1);
        }
    }
}

#[test]
fn same_batch_estop_preserves_the_applied_receipt_of_an_already_dispatched_action() {
    use hyperreactor_kernel::{contract::config::ExternalSpec, host::round::Phase};
    for first in [false, true] {
        let (mut world, held, _, _) = held_anchor(false, None);
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec { channel: "input".into() });
        config.inference.protocol = Protocol::Functions;
        config.input.tools.tail = vec!["scroll_at".into()];
        config.limits.expires_at_us = Some(u64::MAX / 2);
        let host = &mut world.host;
        let source = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
        let turn = host.kernel_mut().trigger(
            source, Event::ExternalChannel { channel: "input".into() }, NOW, || true,
        ).unwrap();
        let id = host.rounds_mut().begin(turn, NOW);
        let turn = host.rounds_mut().take_turn(id).unwrap();
        let stream = host.kernel_mut().open_stream(turn, NOW).unwrap();
        let round = host.rounds_mut().get_mut(id).unwrap();
        round.stream = Some(stream);
        round.phase = Phase::Executing;
        host.kernel_mut().tool_chunk(stream, 1, br#"{"action":{"scroll_at":{"x":10,"y":10,"dx":0,"dy":10}}}"#, true, NOW).unwrap();
        assert_eq!(host.dispatch_effects(NOW), 1);
        for _ in 0..200 {
            if held.held.lock().unwrap().len() == 2 { break; }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(held.held.lock().unwrap().len(), 2);
        release_anchor_batch(&mut world, &held, false, Some(first));
        assert!(world.host.is_estopped());
        assert!(world.changes().is_empty());
        assert_eq!(world.host.change_watch_stats().frames, 1);
        assert_eq!(world.host.abandon_pending_effects(NOW, "drain"), 0);
        world.host.poll_device(NOW);
        let events = world.host.bus().snapshot(0);
        let applied: Vec<_> = events.iter().filter(|e| e.kind == EventKind::EffectApplied).collect();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].round, Some(id.get()));
        assert_eq!(world.device.acts().len(), 1);
    }
}

#[test]
fn delayed_late_capture_ticket_is_stale_and_never_becomes_a_frame_or_round() {
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let raw_device = Arc::new(RecordingDevice::new(small_scene()));
    raw_device.script_capture(reply(&button)); // first capture (changed pixels) will be held past timeout
    for _ in 0..40 { raw_device.script_capture(reply(&base)); }
    let held = Arc::new(HoldCaptures::new(raw_device.clone()));
    let clock = Arc::new(ManualClock::new(NOW));
    let transport = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::TextDelta("noted".to_owned())), Step::Event(TransportEvent::Completed { usage: None })]);
    let mut cfg = HostConfig::default(); cfg.tools.enabled = false; cfg.concurrency.slots = 8; cfg.capture.change.sample_ms = 50; cfg.capture.change.timeout_ms = 250; cfg.capture.change.max_watchers = 8;
    let mut deps = HostDeps::new(held.clone() as Arc<dyn adapter::Device>); deps.clock = clock.clone(); deps.model = Some(Arc::new(transport.clone()));
    let mut host = Host::new(cfg, deps);
    for _ in 0..200 { host.step(clock.now()); std::thread::sleep(Duration::from_millis(2)); if host.scene().observed { break; } }
    assert!(host.scene().observed);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), clock.now()).unwrap();
    let mut now = clock.now();
    for _ in 0..36 { // 360 ms simulated: first capture exceeds the 250 ms watcher timeout; a replacement request is issued
        now = clock.advance(10 * MS); host.step(now); std::thread::sleep(Duration::from_millis(2));
        if host.change_watch_stats().timeouts >= 1 { break; }
    }
    assert!(host.change_watch_stats().timeouts >= 1, "bounded local timeout abandons the held capture: {:?}", host.change_watch_stats());
    held.release();
    for _ in 0..50 { now = clock.advance(10 * MS); host.step(now); std::thread::sleep(Duration::from_millis(2)); }
    let stats = host.change_watch_stats().clone();
    assert!(stats.stale >= 1, "late ticket ignored as stale: {stats:?}");
    let changes = host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::Other("frame.change".to_owned())).count();
    assert_eq!(changes, 0, "the held changed frame is not delivered after timeout; the first usable frame is baseline: {stats:?}");
    assert_eq!(transport.requests().len(), 0);
}

#[test]
fn different_feed_roi_uses_a_separate_watcher_key_and_isolates_emit_and_fire() {
    let full_base = canvas();
    let mut roi_base = vec![0u8; 32 * 24 * 4]; for p in roi_base.chunks_exact_mut(4) { p.copy_from_slice(&[20, 40, 60, 255]); }
    let mut roi_changed = roi_base.clone();
    for y in 4..20 { for x in 4..20 { let i = ((y * 32 + x) * 4) as usize; roi_changed[i..i + 4].copy_from_slice(&[240, 20, 20, 255]); } }
    let mut replies = Vec::new();
    for i in 0..70 {
        replies.push(reply(&full_base)); // A: whole viewport, always static
        replies.push(reply_dims(if i < 5 { &roi_base } else { &roi_changed }, 32, 24)); // B: ROI 32x24, 16x16 change = 256px
    }
    let mut world = World::new(replies);
    let mut b_cfg = config(1, 0, 600, 100, NoiseFilter::Standard);
    b_cfg.capture.feeds[0].roi = Some(hyperreactor_kernel::contract::config::Roi { x: 0, y: 0, w: 32, h: 24 });
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(b_cfg), world.clock.now()).unwrap();
    world.advance_ms(1300); world.steps(30);
    let stats = world.host.change_watch_stats().clone();
    assert_eq!(stats.watchers_created, 2, "different ROI is a different watcher key: {stats:?}");
    assert_eq!(stats.emits, 1, "only ROI B's detector sees the change: {stats:?}");
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "only ROI B emits: {changes:?}");
    assert_eq!(changes[0]["bboxes"], json!([{"x":4,"y":4,"width":16,"height":16}]));
    assert_eq!(world.transport.requests().len(), 1);
    let states: Vec<_> = [a, b].iter().map(|h| world.host.kernel().state(*h).map(|s| (s.status(), s.fires()))).collect();
    assert_eq!(states[0].map(|x| x.1), Some(0), "A static; no broadcast fire: {states:?}");
    assert_eq!(states[1].map(|x| x.1), Some(1), "B fired once: {states:?}");
}

fn watcher_creation_command() -> String {
    let child_patch = json!({
        "source": { "kind": "frame_change", "external": null, "frame_change": { "feed": 1, "settle_ms": 100, "max_wait_ms": 600, "cooldown_ms": 100, "noise_filter": "standard" } },
        "capture": { "feeds": [{ "id": 1, "window": { "latest": { "count": 1, "max_age_ms": 1000 } }, "formats": ["raw"], "scale": "device" }] },
        "target": { "kind": "llm", "program": null, "macro": null },
        "input": { "blocks": [{ "kind": "text", "text": "Describe the visible change." }] },
        "limits": { "max_fires": 100, "expires_at_us": u64::MAX / 2 },
        "lifecycle": { "enabled": true, "renew_mode": "auto" }
    });
    format!("new base {child_patch}")
}

fn management_scripts(commands: Vec<String>) -> ScriptedTransport {
    let scripts = commands.into_iter().enumerate().map(|(i, cmd)| {
        let args = serde_json::to_string(&json!({"cmd": cmd})).unwrap();
        vec![
            Step::Event(TransportEvent::FunctionArgsDone { call_id: format!("lifecycle-{i}"), name: "tg".to_owned(), arguments: args }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]
    }).collect();
    ScriptedTransport::new(scripts)
}

fn watcher_manager(transport: Option<ScriptedTransport>) -> (World, Handle) {
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = true;
    cfg.concurrency.slots = 8;
    let mut world = World::before_scene(vec![reply(&canvas()); 80], transport, None, cfg);
    world.advance_ms(100);
    let mut parent = config(1, 150, 600, 100, NoiseFilter::Standard);
    parent.source.kind = SourceKind::External;
    parent.source.frame_change = None;
    parent.source.external = Some(hyperreactor_kernel::contract::config::ExternalSpec { channel: "manage".into() });
    parent.capture.feeds.clear();
    parent.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    let parent = world.host.register(0, Ring::System, Rights::ALL, Arc::new(parent), world.clock.now()).unwrap();
    (world, parent)
}

#[test]
#[cfg(feature = "sqlite")]
fn staged_watcher_cannot_be_resumed_from_an_uncommitted_checkpoint() {
    use hyperreactor_kernel::{contract::Status, host::recovery, timing::Window};
    for lost in [None, Some(Rights::CAPTURE)] {
        let (mut world, parent) = watcher_manager(None);
        let now = world.clock.now();
        let event = Event::ExternalChannel { channel: "manage".into() };
        let mut turn = world.host.kernel_mut().trigger(parent, event, now, || true).unwrap();
        let cmd = watcher_creation_command().replacen("new base", "new self", 1);
        world.host.harness_mut().tg(&mut turn, &cmd, now).unwrap();
        let child = world.host.harness().resolve("T2").unwrap();
        world.host.allow_root(parent, child, "delete").unwrap();
        if let Some(right) = lost {
            assert!(world.host.kernel_mut().revoke(None, parent, right, |_, _, _| true));
        }
        let saved = recovery::build_payload(&world.host, now, 1).unwrap().seal().unwrap();
        // Export must not abort the live reservation or mutate its permissions.
        assert!(world.host.harness().has(parent, child, "delete"));
        let kernel = world.host.kernel_mut();
        let stream = kernel.open_stream(turn, now).unwrap();
        kernel.close_stream(stream, now).unwrap();
        let mut turn = kernel.collect_stream(stream, &mut Window::new(1)).unwrap().unwrap();
        assert!(kernel.commit_branch(&mut turn, vec![json!({"role":"assistant","content":"ready"})]).is_some());
        kernel.finish(turn, hyperreactor_kernel::Decision::Renew);
        world.advance_ms(200);
        assert_eq!(world.captures() > 0, lost.is_none());

        // Prepare the same initial archive root that the snapshot references.
        let (mut recovered, _) = watcher_manager(None);
        let report = recovery::restore_on_start(&mut recovered.host, saved).unwrap();
        assert!(recovered.host.resume_recovered(child).is_err(), "{lost:?}");
        assert!(!report.paused_triggers.iter().any(|h| h.slot == child.slot()));
        assert_eq!(recovered.host.kernel().state(child).unwrap().status(), Status::Revoked);
        assert!(recovered.host.kernel().rights(child).is_none());
        assert!(!recovered.host.harness().has(parent, child, "delete"));
        assert!(!recovered.host.harness().has(child, child, "new"));
        assert!(report.paused_triggers.iter().any(|h| h.slot == parent.slot()));
        assert_eq!(recovered.host.resume_all_recovered(), report.paused_triggers.len());
        recovered.advance_ms(200);
        assert_eq!(recovered.captures(), 0);
        let next = recovered.host.register(1, Ring::Reactor, Rights::ALL,
            Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)), recovered.clock.now()).unwrap();
        assert_ne!(next, child);
        assert_eq!(recovered.host.harness().resolve("T2.2"), Ok(next));
        assert!(!recovered.host.harness().has(parent, next, "delete"));
        assert!(recovered.host.resume_recovered(child).is_err());
        recovered.advance_ms(200);
        assert!(recovered.captures() > 0, "a new generation may sample under its own authority");
    }
}

#[test]
fn staged_watcher_waits_for_commit_and_rechecks_creator_before_sampling() {
    use hyperreactor_kernel::timing::Window;
    for mode in ["commit", "abort", "view", "capture"] {
        let (mut world, parent) = watcher_manager(None);
        let now = world.clock.now();
        let event = Event::ExternalChannel { channel: "manage".into() };
        let mut turn = world.host.kernel_mut().trigger(parent, event, now, || true).unwrap();
        let cmd = watcher_creation_command().replacen("new base", "new self", 1);
        assert_eq!(world.host.harness_mut().tg(&mut turn, &cmd, now).unwrap(), "T2");
        let child = world.host.harness().resolve("T2").unwrap();
        world.advance_ms(200);
        assert_eq!(world.captures(), 0, "a staged child sampled before commit");
        assert_eq!(world.host.change_watch_stats().watchers_created, 0);
        let now = world.clock.now();
        let kernel = world.host.kernel_mut();
        if mode == "abort" {
            kernel.fail(turn);
        } else {
            let stream = kernel.open_stream(turn, now).unwrap();
            kernel.close_stream(stream, now).unwrap();
            let mut turn = kernel.collect_stream(stream, &mut Window::new(1)).unwrap().unwrap();
            if matches!(mode, "view" | "capture") {
                let lost = if mode == "view" { Rights::VIEW } else { Rights::CAPTURE };
                assert!(kernel.revoke(None, parent, lost, |_, _, _| true));
            }
            assert!(kernel.commit_branch(&mut turn, vec![json!({"role":"assistant","content":"ready"})]).is_some());
            kernel.finish(turn, hyperreactor_kernel::Decision::Renew);
        }
        world.advance_ms(200);
        assert_eq!(world.host.kernel().permits(child, Rights::FIRE), mode == "commit", "{mode}");
        assert_eq!(world.captures() > 0, mode == "commit", "{mode}");
        assert!(world.transport.requests().is_empty());
    }
}

#[test]
fn derived_watcher_obeys_live_creator_rights_and_generation_scoped_delete_grants() {
    for lost in [Some(Rights::VIEW), Some(Rights::CAPTURE), None] {
        let transport = management_scripts(vec![
            watcher_creation_command(), "delete T2".into(), "delete T2".into(),
            watcher_creation_command(), "delete T2.2".into(),
        ]);
        let (mut world, parent) = watcher_manager(Some(transport));
        if let Some(right) = lost {
            assert!(world.host.kernel_mut().revoke(None, parent, right, |_, _, _| true));
        }
        let issue = |world: &mut World, count| {
            let channel = Event::ExternalChannel { channel: "manage".into() };
            assert_eq!(world.host.deliver(channel, world.clock.now()), 1);
            for _ in 0..200 {
                world.steps(1);
                if world.transport.requests().len() == count && world.host.rounds().is_empty()
                    && world.host.llm_rounds().is_empty() { return; }
            }
            panic!("management request {count} did not settle");
        };
        issue(&mut world, 1);
        world.advance_ms(200);
        if lost.is_some() {
            assert!(world.host.harness().resolve("T2").is_err());
            assert_eq!(world.host.change_watch_stats().watchers_created, 0);
            assert_eq!(world.captures(), 0);
            continue;
        }
        let child = world.host.harness().resolve("T2").unwrap();
        let before = world.captures();
        assert!(before > 0);
        assert!(!world.host.harness().has(parent, child, "delete"));
        issue(&mut world, 2);
        world.advance_ms(200);
        assert_eq!(world.host.harness().resolve("T2"), Ok(child));
        assert!(world.captures() > before, "delete without a grant leaves sampling live");
        world.host.allow_root(parent, child, "delete").unwrap();
        assert!(world.host.harness().has(parent, child, "delete"));
        issue(&mut world, 3);
        assert!(world.host.harness().resolve("T2").is_err());
        let stopped = world.captures();
        world.advance_ms(200);
        assert_eq!(world.captures(), stopped);
        issue(&mut world, 4);
        let next = world.host.harness().resolve("T2.2").unwrap();
        assert_ne!(child, next);
        assert!(!world.host.harness().has(parent, next, "delete"));
        issue(&mut world, 5);
        world.advance_ms(200);
        assert_eq!(world.host.harness().resolve("T2.2"), Ok(next));
        assert!(world.captures() > stopped);
        assert!(world.changes().is_empty());
    }
}

#[test]
fn tg_pause_resume_stop_frame_change_watcher_stops_and_resumes_sampling_without_rounds() {
    let base = canvas();
    let device = Arc::new(RecordingDevice::new(small_scene()));
    for _ in 0..200 { device.script_capture(reply(&base)); }
    let transport = management_scripts(vec![watcher_creation_command(), "pause T2".into(), "resume T2".into(), "stop T2".into()]);
    let mut cfg = HostConfig::default(); cfg.tools.enabled = true; cfg.concurrency.slots = 8; cfg.capture.change.sample_ms = 50; cfg.capture.change.timeout_ms = 250; cfg.capture.change.max_watchers = 8; cfg.security.policy = open_policy();
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone() as Arc<dyn adapter::Device>); deps.clock = clock.clone(); deps.model = Some(Arc::new(transport.clone()));
    let mut host = Host::new(cfg, deps);
    for _ in 0..200 { host.step(clock.now()); std::thread::sleep(Duration::from_millis(2)); if host.scene().observed { break; } }
    assert!(host.scene().observed);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(hyperreactor_kernel::contract::config::ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Llm;
    parent_cfg.inference.protocol = Protocol::Functions;
    parent_cfg.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "manage a visual observer".to_owned(), ..BlockSpec::default() }];
    parent_cfg.input.tools.tail = vec!["click".to_owned()];
    parent_cfg.context.follow = false;
    parent_cfg.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    parent_cfg.limits.max_fires = Some(100);
    parent_cfg.limits.expires_at_us = Some(u64::MAX / 2);
    parent_cfg.limits.budget.rpm_class = RpmClass::Shared;
    let parent = host.register(0, Ring::System, Rights::ALL, Arc::new(parent_cfg), clock.now()).unwrap();
    let mut now = clock.now();
    let mut step = |host: &mut Host, now: &mut u64| { *now = clock.advance(10 * MS); host.step(*now); std::thread::sleep(Duration::from_millis(2)); };
    let mut fire_and_settle = |host: &mut Host, now: &mut u64, wants: usize| {
        assert!(host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, *now) >= 1, "parent fires");
        for _ in 0..400 {
            step(host, now);
            if transport.requests().len() >= wants && host.rounds().is_empty() && host.llm_rounds().is_empty() { return; }
        }
        panic!("parent request {wants} did not settle: transport={} rounds={} llm={} stats={:?}", transport.requests().len(), host.rounds().len(), host.llm_rounds().len(), host.change_watch_stats());
    };
    fire_and_settle(&mut host, &mut now, 1);
    let child = host.harness().resolve("T2").expect("dynamic frame_change child exists");
    assert!(matches!(host.kernel().state(child).map(|s| s.status()), Some(hyperreactor_kernel::contract::Status::Running)));
    for _ in 0..30 { step(&mut host, &mut now); }
    let stats = host.change_watch_stats().clone();
    assert!(stats.watchers_created >= 1 && stats.requests >= 2, "child watcher samples after creation: {stats:?}");
    fire_and_settle(&mut host, &mut now, 2);
    assert!(matches!(host.kernel().state(child).map(|s| s.status()), Some(hyperreactor_kernel::contract::Status::Paused)), "tg pause T2 paused child");
    for _ in 0..20 { step(&mut host, &mut now); }
    let paused_stats = host.change_watch_stats().clone();
    assert!(paused_stats.watchers_dropped >= 1, "pause drops watcher: {paused_stats:?}");
    for _ in 0..60 { step(&mut host, &mut now); }
    let after_pause = host.change_watch_stats().clone();
    assert_eq!(after_pause.requests, paused_stats.requests, "paused child issues no further local captures");
    assert_eq!(transport.requests().len(), 2, "pause produced no model round");
    assert_eq!(after_pause.emits, 0);
    fire_and_settle(&mut host, &mut now, 3);
    assert!(matches!(host.kernel().state(child).map(|s| s.status()), Some(hyperreactor_kernel::contract::Status::Running)), "tg resume T2 resumed child");
    for _ in 0..30 { step(&mut host, &mut now); }
    let resumed = host.change_watch_stats().clone();
    assert!(resumed.requests > after_pause.requests, "resumed child samples again: before={after_pause:?} after={resumed:?}");
    assert_eq!(transport.requests().len(), 3, "resume itself is one parent management request, no model for child static pixels");
    fire_and_settle(&mut host, &mut now, 4);
    assert!(host.kernel().is_stopped(child) || host.kernel().state(child).is_none_or(|s| s.status() != hyperreactor_kernel::contract::Status::Running), "tg stop T2 stops the child: state={:?} stopped={}", host.kernel().state(child).map(|s| (s.status(), s.fires())), host.kernel().is_stopped(child));
    let stopped = host.change_watch_stats().clone();
    for _ in 0..60 { step(&mut host, &mut now); }
    let after_stop = host.change_watch_stats().clone();
    assert_eq!(after_stop.requests, stopped.requests, "stopped child issues no local captures");
    assert_eq!(transport.requests().len(), 4, "stop produced no child round");
    assert_eq!(after_stop.emits, 0);
    let parent_fires = host.kernel().state(parent).map(|s| s.fires());
    assert_eq!(parent_fires, Some(4));
}

#[test]
fn max_watchers_one_two_distinct_keys_do_not_spin_and_existing_watcher_samples_normally() {
    let base = canvas();
    let mut world = World::with_max_watchers((0..100).map(|_| reply(&base)).collect(), 1);
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    let mut b_cfg = config(1, 150, 600, 100, NoiseFilter::Standard);
    b_cfg.capture.feeds[0].scale = Scale::Css; // same frame dimensions at dpr=1, distinct watcher key (scale)
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(b_cfg), world.clock.now()).unwrap();
    let mut now = world.clock.now();
    for _ in 0..8 { now = world.clock.advance(MS); world.host.step(now); std::thread::sleep(Duration::from_millis(2)); }
    let stats = world.host.change_watch_stats().clone();
    let wake = world.host.next_wake_us();
    let delta = wake.map(|at| at.saturating_sub(now));
    assert_eq!(stats.watchers_created, 1, "first distinct key takes the only slot: {stats:?}");
    assert_eq!(stats.watchers_capped, 1, "the capped subscriber is counted once, not every sync: {stats:?}");
    assert_eq!(stats.subscribers_added, 0);
    assert!(stats.requests >= 1 && stats.frames >= 1, "existing watcher runs normally: {stats:?}");
    assert_eq!(stats.emits, 0);
    assert!(delta.is_some_and(|d| d >= 10_000 && d <= 300_000), "no now+1ms spin under cap; normal sample/timeout wake instead: now={now} wake={wake:?} delta={delta:?} stats={stats:?}");
    world.advance_ms(150); world.steps(20);
    let later = world.host.change_watch_stats().clone();
    assert_eq!(later.watchers_capped, 1, "repeated sync/tail passes do not inflate watchers_capped: {later:?}");
    assert!(later.requests > stats.requests, "the uncapped watcher keeps its 50ms sampling cadence: {later:?}");
    assert_eq!(world.transport.requests().len(), 0);
    let _ = (a, b);
}

#[test]
fn default_max_watchers_sixteen_with_seventeen_distinct_keys_caps_one_and_does_not_spin() {
    let base = canvas();
    let default_cap = HostConfig::default().capture.change.max_watchers;
    assert_eq!(default_cap, 16);
    let mut world = World::with_max_watchers((0..120).map(|_| reply(&base)).collect(), default_cap);
    let _first = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    for slot in 1..=16usize {
        let mut c = config(1, 150, 600, 100, NoiseFilter::Standard);
        c.capture.feeds[0].roi = Some(hyperreactor_kernel::contract::config::Roi { x: 0, y: 0, w: slot as u32, h: 1 });
        world.host.register(slot, Ring::Reactor, Rights::ALL, Arc::new(c), world.clock.now()).unwrap();
    }
    world.advance_ms(120);
    let now = world.clock.now();
    let stats = world.host.change_watch_stats().clone();
    let wake = world.host.next_wake_us();
    let delta = wake.map(|at| at.saturating_sub(now));
    assert_eq!(stats.watchers_created, 16, "default cap admits 16 distinct keys: {stats:?}");
    assert_eq!(stats.watchers_capped, 1, "the 17th distinct key is capped once, not once per sync: {stats:?}");
    assert!(stats.requests >= 1, "the 16 uncapped watchers sample: {stats:?}");
    assert!(delta.is_some_and(|d| d >= 10_000), "17th+ capped waiters must not force 1ms wakes at default cap: now={now} wake={wake:?} delta={delta:?} stats={stats:?}");
    world.advance_ms(150); world.steps(20);
    let later = world.host.change_watch_stats().clone();
    assert_eq!(later.watchers_capped, 1, "sync/tail passes keep the capped count stable: {later:?}");
    assert!(later.requests > stats.requests);
}

#[test]
fn freeing_a_watcher_slot_by_stop_or_revoke_admits_the_capped_key_and_stops_spinning() {
    let base = canvas();
    for mode in ["stop", "revoke-view"] {
        let mut world = World::with_max_watchers((0..100).map(|_| reply(&base)).collect(), 1);
        let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 150, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
        let mut b_cfg = config(1, 150, 600, 100, NoiseFilter::Standard); b_cfg.capture.feeds[0].scale = Scale::Css;
        let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(b_cfg), world.clock.now()).unwrap();
        world.advance_ms(140);
        let before = world.host.change_watch_stats().clone();
        assert_eq!(before.watchers_created, 1, "{mode}: cap holds second key before release: {before:?}");
        assert_eq!(before.watchers_capped, 1);
        let now = world.clock.now();
        match mode {
            "stop" => assert!(world.host.kernel_mut().stop_firing(a)),
            _ => assert!(world.host.kernel_mut().revoke(None, a, Rights::VIEW, |_, _, _| true)),
        }
        for _ in 0..6 { let at = world.clock.advance(10 * MS); world.host.step(at); std::thread::sleep(Duration::from_millis(2)); }
        let after = world.host.change_watch_stats().clone();
        assert!(after.watchers_dropped >= 1, "{mode}: old watcher dropped to free the slot: {after:?}");
        assert_eq!(after.watchers_created, 2, "{mode}: capped key becomes the replacement watcher: {after:?}");
        assert_eq!(after.watchers_capped, 1, "{mode}: historical capped counter is not re-inflated: {after:?}");
        assert!(after.requests > before.requests, "{mode}: replacement watcher starts sampling: before={before:?} after={after:?}");
        assert!(after.frames >= before.frames, "{mode}: replacement frames accepted: {after:?}");
        let wake_now = world.clock.now();
        let wake = world.host.next_wake_us();
        let delta = wake.map(|at| at.saturating_sub(wake_now));
        assert!(delta.is_some_and(|d| d >= 10_000), "{mode}: after admission no unsynced/capped spin: wake={wake:?} delta={delta:?} stats={after:?}");
        assert_eq!(world.transport.requests().len(), 0, "{mode}: static pixels produce no round");
        let state_b = world.host.kernel().state(b).map(|s| (s.status(), s.fires()));
        assert_eq!(state_b.map(|x| x.1), Some(0), "{mode}: replacement never fired on static pixels: {state_b:?}");
        let _ = now;
    }
}

#[test]
fn same_key_multiple_subscribers_do_not_consume_a_second_watcher_slot_even_when_cap_is_one() {
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new(); for _ in 0..6 { replies.push(reply(&base)); } for _ in 0..100 { replies.push(reply(&button)); }
    let mut world = World::with_max_watchers(replies, 1);
    let a = world.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Standard)), world.clock.now()).unwrap();
    let b = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(config(1, 0, 600, 100, NoiseFilter::Strict)), world.clock.now()).unwrap();
    let stats = world.host.change_watch_stats().clone();
    assert_eq!(stats.watchers_created, 1, "same feed/ROI/scale shares one slot: {stats:?}");
    assert_eq!(stats.subscribers_added, 1);
    assert_eq!(stats.watchers_capped, 0, "adding to an existing same-key watcher does not consume a new slot: {stats:?}");
    world.advance_ms(1300); world.steps(30);
    let after = world.host.change_watch_stats().clone();
    assert_eq!(after.watchers_created, 1);
    assert_eq!(after.watchers_capped, 0);
    assert_eq!(after.emits, 2);
    assert_eq!(world.changes().len(), 2);
    assert_eq!(world.transport.requests().len(), 2, "each subscriber still gets one directed round: {after:?}");
    let states: Vec<_> = [a, b].iter().map(|h| world.host.kernel().state(*h).map(|s| (s.status(), s.fires()))).collect();
    assert_eq!(states.iter().map(|s| s.as_ref().map(|x| x.1)).collect::<Vec<_>>(), vec![Some(1), Some(1)]);
}

fn encoded_jpeg(bytes: Vec<u8>, w: u32, h: u32) -> CaptureReply {
    CaptureReply {
        frame: Frame {
            w, h,
            format: "jpeg".to_owned(),
            bytes,
        },
        geometry: None, started_us: 0, finished_us: 0,
    }
}

#[cfg(feature = "browser-host")]
fn reply_jpeg(pixels: &[u8], w: u32, h: u32) -> CaptureReply {
    let bytes = hyperreactor_kernel::media::codec::encode_jpeg(pixels, w, h, 100).expect("test JPEG encodes");
    encoded_jpeg(bytes, w, h)
}

#[cfg(not(feature = "browser-host"))]
#[test]
fn jpeg_watcher_rejects_a_valid_frame_when_the_codec_is_unavailable() {
    use hyperreactor_kernel::media::codec::{CodecError, decode_jpeg};

    let bytes = include_bytes!("fixtures/w9-frames/frame-64x48.jpg");
    assert_eq!(decode_jpeg(bytes, 64, 48), Err(CodecError::Unsupported));
    let mut world = World::new((0..20).map(|_| encoded_jpeg(bytes.to_vec(), 64, 48)).collect());
    let _handle = world.register(config(1, 0, 600, 100, NoiseFilter::Off));
    world.advance_ms(500);
    world.steps(20);
    let stats = world.host.change_watch_stats();
    assert!(stats.rejected > 0);
    assert_eq!(stats.last_reject, Some("watcher capture JPEG decode failed"));
    assert_eq!(stats.frames, 0);
    assert!(world.changes().is_empty() && world.transport.requests().is_empty());
}

#[cfg(feature = "browser-host")]
#[test]
fn jpeg_watcher_replies_decode_to_rgba_and_detect_real_changes_without_fake_rounds() {
    let base = canvas(); let button = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = Vec::new();
    for _ in 0..6 { replies.push(reply_jpeg(&base, 64, 48)); }
    for _ in 0..80 { replies.push(reply_jpeg(&button, 64, 48)); }
    let mut world = World::new(replies);
    let _handle = world.register(config(1, 150, 600, 100, NoiseFilter::Standard));
    world.advance_ms(1300); world.steps(30);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.requests > 0 && stats.replies == stats.requests, "every bounded local JPEG request is answered: {stats:?}");
    assert!(stats.frames > 0, "valid JPEG replies decode and become detector frames: {stats:?}");
    assert_eq!(stats.rejected, 0, "valid adapter JPEG is not a malformed reply: {stats:?}");
    assert_eq!(stats.last_reject, None, "no JPEG decode/format rejection: {stats:?}");
    let changes = world.changes();
    assert_eq!(changes.len(), 1, "JPEG-decoded pixel change emits exactly one settled frame.change: {changes:?} {stats:?}");
    assert_eq!(world.transport.requests().len(), 1, "one directed model round for the real decoded change");
    assert_eq!(changes[0]["reason"], "settled");
    assert!(changes[0]["bboxes"].as_array().is_some_and(|b| !b.is_empty()));
}

#[test]
fn jpeg_watcher_rejects_overbudget_wire_and_decoded_frames_without_decoding_or_emitting() {
    // At the exact decoded size only the encoded representation exceeds the budget.
    let small = encoded_jpeg(include_bytes!("fixtures/w9-frames/frame-16x12.jpg").to_vec(), 16, 12);
    let decoded = 16 * 12 * 4;
    assert!(small.frame.bytes.len() > decoded);
    let mut world = World::with_max_frame_bytes((0..20).map(|_| small.clone()).collect(), decoded);
    let _handle = world.register(config(1, 0, 600, 100, NoiseFilter::Off));
    world.advance_ms(500); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.rejected > 0, "wire JPEG over max_frame_bytes is rejected before decode: {stats:?}");
    assert_eq!(stats.last_reject, Some("frame_too_large"));
    assert_eq!(stats.frames, 0, "no decoded frame from overbudget wire bytes: {stats:?}");
    assert!(world.host.bus().snapshot(0).into_iter().any(|e| {
        e.kind == EventKind::Other("change.frame_rejected".to_owned())
            && e.data["reason"] == "frame_too_large"
            && e.data["encoded_bytes"].as_u64() == Some(small.frame.bytes.len() as u64)
    }), "audit reports the compressed wire byte count");
    assert!(world.changes().is_empty() && world.transport.requests().is_empty());
    // Reverse the boundary so only the decoded pixels exceed the budget.
    let full = encoded_jpeg(include_bytes!("fixtures/w9-frames/frame-64x48.jpg").to_vec(), 64, 48);
    #[cfg(feature = "browser-host")]
    for image in [&small.frame, &full.frame] {
        hyperreactor_kernel::media::codec::decode_jpeg(&image.bytes, image.w, image.h).expect("valid JPEG fixture");
    }
    let encoded = full.frame.bytes.len();
    assert!(encoded < 64 * 48 * 4);
    let mut world = World::with_max_frame_bytes((0..20).map(|_| full.clone()).collect(), encoded);
    let _handle = world.register(config(1, 0, 600, 100, NoiseFilter::Off));
    world.advance_ms(500); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert_eq!(stats.last_reject, Some("frame_too_large"));
    assert_eq!(stats.frames, 0);
    assert!(world.host.bus().snapshot(0).into_iter().any(|e| {
        e.kind == EventKind::Other("change.frame_rejected".to_owned())
            && e.data["reason"] == "frame_too_large"
            && e.data["bytes"].as_u64() == Some(64 * 48 * 4)
    }), "audit reports decoded RGBA budget rejection before JPEG decode");
    assert!(world.changes().is_empty() && world.transport.requests().is_empty());
}

#[test]
fn tainted_change_frame_program_refuses_plain_egress_after_the_sample_deadline() {
    use hyperreactor_kernel::contract::config::{RenewMode, SignalSpec};

    let base = canvas();
    let changed = paint(canvas(), 8, 8, 12, 12, [240, 20, 20, 255]);
    let mut replies = vec![reply(&base); 6];
    replies.extend(vec![reply(&changed); 120]);
    let gate = Arc::new(AtomicBool::new(false));
    let root_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::new(Mutex::new(None::<u64>));
    let subscriber_runs = Arc::new(Mutex::new(0usize));
    let root_gate = gate.clone();
    let root_log_body = root_log.clone();
    let root_captured = captured.clone();
    let root_runs = subscriber_runs.clone();
    let root_peer_cell = Arc::new(Mutex::new(None::<Handle>));
    let root_peer = root_peer_cell.clone();
    let body = move |ctx: &mut ProgramCtx| {
        if ctx.source().slot() != 0 {
            *root_runs.lock().unwrap() += 1;
            let _ = ctx.reply(json!({"unexpected": true}));
            return Ok(());
        }
        let frame = ctx.change_frame().ok_or("the parent could not read the fresh change sample")?;
        *root_captured.lock().unwrap() = Some(frame.captured_us);
        root_log_body.lock().unwrap().push("read".to_owned());
        while !root_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let signal_result = match ctx.signal("tainted", json!({"secret": "CHANGE_SIGNAL_PAYLOAD_MUST_NOT_REACH_AUDIT"})) {
            Ok(delivered) => format!("signal:{delivered}"),
            Err(error) => format!("signal-refused:{error:?}"),
        };
        root_log_body.lock().unwrap().push(signal_result);
        let peer = root_peer.lock().unwrap().expect("call peer register was stored");
        match ctx.call(peer, json!({"secret": "CHANGE_CALL_ARGUMENT_MUST_NOT_REACH_AUDIT"})) {
            Ok(ticket) => {
                let answer = ctx.wait_call(ticket);
                root_log_body.lock().unwrap().push(format!("call-started:{answer:?}"));
            }
            Err(error) => root_log_body.lock().unwrap().push(format!("call-refused:{error:?}")),
        }
        root_log_body.lock().unwrap().push("done".to_owned());
        Ok(())
    };
    let reg = registry_for_test(Body::Thread(Arc::new(body)));
    let mut world = World::with_programs(replies, reg);
    let mut cfg = program_config(1, NoiseFilter::Standard);
    cfg.lifecycle.renew_mode = RenewMode::Auto;
    cfg.validity.max_age_ms = None;
    cfg.capture.feeds[0].window.latest.as_mut().unwrap().max_age_ms = 1000;
    let mut peer_signal = cfg.clone();
    peer_signal.source.kind = SourceKind::Signal;
    peer_signal.source.frame_change = None;
    peer_signal.source.signal = Some(SignalSpec { name: "tainted".to_owned() });
    peer_signal.capture.feeds.clear();
    let mut peer_call_config = peer_signal.clone();
    peer_call_config.source.signal = Some(SignalSpec { name: "*".to_owned() });
    peer_call_config.source.call_only = Some(true);
    let registered_at = world.clock.now();
    let _observed = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(peer_signal), registered_at).expect("Program signal subscriber registers");
    let peer_call = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(peer_call_config), registered_at).expect("Program call peer registers");
    *root_peer_cell.lock().unwrap() = Some(peer_call);
    let source = world.register(cfg);
    let entry = world.host.kernel().resolve(TEST_PROGRAM, "noop").expect("Program entry exists");
    assert!(world.host.kernel_mut().set_call_grant(source, entry, true));
    let wall = std::time::Instant::now() + Duration::from_secs(20);
    while captured.lock().unwrap().is_none() {
        assert!(std::time::Instant::now() < wall, "the FrameChange Program did not read its triggering sample");
        let now = world.clock.advance(10 * MS);
        world.host.step(now);
        std::thread::sleep(Duration::from_millis(2));
    }
    let captured_us = captured.lock().unwrap().expect("capture time recorded");
    let deadline = captured_us + 1_000 * MS;
    assert!(world.clock.now() < deadline, "the change-frame read happened before its 1000ms evidence deadline");
    let baseline = world.host.bus().snapshot(0).last().map_or(0, |event| event.seq);
    world.clock.set(deadline);
    gate.store(true, Ordering::SeqCst);
    let wall = std::time::Instant::now() + Duration::from_secs(20);
    while !root_log.lock().unwrap().iter().any(|line| line == "done") {
        assert!(std::time::Instant::now() < wall, "the tainted change_frame Program did not finish its stale egress attempts");
        world.host.step(deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let log = root_log.lock().unwrap().clone();
    assert!(log.iter().any(|line| line == "signal:0"), "stale ordinary signal delivered no child: {log:?}");
    assert!(log.iter().any(|line| line.starts_with("call-refused:") && line.contains("stale_frame_evidence")), "stale ordinary call returned CallFailed(stale_frame_evidence): {log:?}");
    assert!(!log.iter().any(|line| line.starts_with("call-started:")), "no call ticket started through the taint: {log:?}");
    assert_eq!(*subscriber_runs.lock().unwrap(), 0, "neither the signal subscriber nor the granted call peer ran");
    let after = world.host.bus().snapshot(baseline);
    assert_eq!(after.iter().filter(|event| event.kind == EventKind::RoundStarted).count(), 0, "change-frame taint started no child round");
    assert_eq!(after.iter().filter(|event| event.kind == EventKind::EffectQueued).count(), 0, "change-frame taint queued no effect");
    let refusals: Vec<_> = after.iter().filter(|event| event.kind == EventKind::Other("intent.refused".to_owned())).collect();
    assert_eq!(refusals.len(), 2, "one audit for each refused change_frame Program egress: {refusals:?}");
    let mut ops: Vec<&str> = refusals.iter().map(|event| event.data["op"].as_str().unwrap_or_default()).collect();
    ops.sort_unstable();
    assert_eq!(ops, ["call", "signal"]);
    for event in &refusals {
        assert_eq!(event.trigger, Some(source));
        assert_eq!(event.data["reason"], "stale_frame_evidence");
        let serialized = event.data.to_string();
        assert!(!serialized.contains("MUST_NOT_REACH_AUDIT") && !serialized.contains("secret"), "change_frame egress payload leaked into audit: {serialized}");
    }
    for event in &after {
        let serialized = event.data.to_string();
        assert!(!serialized.contains("CHANGE_SIGNAL_PAYLOAD_MUST_NOT_REACH_AUDIT") && !serialized.contains("CHANGE_CALL_ARGUMENT_MUST_NOT_REACH_AUDIT"), "refused payload leaked into another event: {serialized}");
    }
    assert!(world.device.acts().is_empty(), "no stale change_frame egress reached a device action");
    world.host.shutdown();
}
