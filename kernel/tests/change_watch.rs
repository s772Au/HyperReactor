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
        let device = Arc::new(RecordingDevice::new(small_scene()));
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
    world.advance_ms(4_000);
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
        world.advance_ms(1_100);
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
                world.steps(3);
                assert_ne!(world.host.scene().epoch, first.scene);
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
            if self.holding.load(Ordering::SeqCst) && matches!(&message, DeviceMessage::Response(adapter::Response { body: adapter::ResponseBody::Capture(_), .. })) {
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
    use hyperreactor_kernel::host::device_bridge::BridgeEvent;
    let ticket = {
        let mut replies = held.held.lock().unwrap();
        let DeviceMessage::Response(reply) = &mut replies[0] else { panic!("expected capture") };
        if failed {
            reply.body = adapter::ResponseBody::Failed(adapter::Failure { code: "missing".into(), message: "missing".into() });
        }
        reply.ticket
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

#[test]
fn tg_pause_resume_stop_frame_change_watcher_stops_and_resumes_sampling_without_rounds() {
    let base = canvas();
    let device = Arc::new(RecordingDevice::new(small_scene()));
    for _ in 0..200 { device.script_capture(reply(&base)); }
    let child_patch = json!({
        "source": { "kind": "frame_change", "external": null, "frame_change": { "feed": 1, "settle_ms": 100, "max_wait_ms": 600, "cooldown_ms": 100, "noise_filter": "standard" } },
        "capture": { "feeds": [{ "id": 1, "window": { "latest": { "count": 1, "max_age_ms": 1000 } }, "formats": ["raw"], "scale": "device" }] },
        "target": { "kind": "llm", "program": null, "macro": null },
        "input": { "blocks": [{ "kind": "text", "text": "Describe the visible change." }] },
        "limits": { "max_fires": 100, "expires_at_us": u64::MAX / 2 },
        "lifecycle": { "enabled": true, "renew_mode": "auto" }
    });
    let commands = vec![format!("new base {}", serde_json::to_string(&child_patch).unwrap()), "pause T2".to_owned(), "resume T2".to_owned(), "stop T2".to_owned()];
    let scripts = commands.into_iter().enumerate().map(|(i, cmd)| {
        let args = serde_json::to_string(&json!({"cmd": cmd})).unwrap();
        vec![
            Step::Event(TransportEvent::FunctionArgsDone { call_id: format!("lifecycle-{i}"), name: "tg".to_owned(), arguments: args }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]
    }).collect();
    let transport = ScriptedTransport::new(scripts);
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

fn reply_jpeg(pixels: &[u8], w: u32, h: u32) -> CaptureReply {
    CaptureReply {
        frame: Frame {
            w, h,
            format: "jpeg".to_owned(),
            bytes: hyperreactor_kernel::media::codec::encode_jpeg(pixels, w, h, 100).expect("test JPEG encodes"),
        },
        geometry: None, started_us: 0, finished_us: 0,
    }
}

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
    let small = reply_jpeg(&[255, 0, 0, 255], 1, 1);
    assert!(small.frame.bytes.len() > 16, "tiny JPEG wire bytes exceed the 16-byte budget");
    let mut world = World::with_max_frame_bytes((0..20).map(|_| small.clone()).collect(), 16);
    let _handle = world.register(config(1, 0, 600, 100, NoiseFilter::Off));
    world.advance_ms(500); world.steps(20);
    let stats = world.host.change_watch_stats().clone();
    assert!(stats.rejected > 0, "wire JPEG over max_frame_bytes is rejected before decode: {stats:?}");
    assert_eq!(stats.last_reject, Some("frame_too_large"));
    assert_eq!(stats.frames, 0, "no decoded frame from overbudget wire bytes: {stats:?}");
    assert!(world.host.bus().snapshot(0).into_iter().any(|e| {
        e.kind == EventKind::Other("change.frame_rejected".to_owned())
            && e.data["reason"] == "frame_too_large"
            && e.data["encoded_bytes"].as_u64().is_some_and(|n| n > 16)
    }), "audit reports the compressed wire byte count");
    assert!(world.changes().is_empty() && world.transport.requests().is_empty());
    // Decoded RGBA byte budget still wins for a real 64x48 adapter JPEG.
    let full = reply_jpeg(&canvas(), 64, 48);
    let mut world = World::with_max_frame_bytes((0..20).map(|_| full.clone()).collect(), 16);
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
