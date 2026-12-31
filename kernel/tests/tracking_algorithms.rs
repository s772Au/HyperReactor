//! P04 / G-12: host-published tracking algorithms through formal config and
//! scripted model output. Only trusted Rust supplies predictors; JSON never
//! carries code/source/factories. The tracker keeps all host policy bounds and
//! submits only measured candidate centers, never a predicted coordinate.
#[path = "support/tracking_frame.rs"]
mod tracking_frame;
use tracking_frame::tracking_frame;

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, Candidate, SceneInfo, Viewport},
    contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind, TargetKind}},
    host::{
        Host, HostDeps, ManualClock,
        config::{CandidateFeedConfig, CandidateRoi, HostConfig, TrackingAlgorithmConfig, TrackingAlgorithmKind, TrackingConfig, TrackingAlgorithmRefConfig, VisionConfig, VisionTrackConfig},
        testing::{RecordingDevice, scene},
        tracking::{RegisterAlgorithmError, TrackAlgorithmId, TrackAlgorithmKind as PublicKind},
    },
    obs::EventKind,
    security::{Mode, Rule},
    tracking::{History, Predictor},
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 2_000_000;
const GO: &str = "go";

fn scene_at(epoch: u64, revision: u64, dpr: f64) -> SceneInfo {
    let mut s = scene("https://example.com/app", epoch, revision);
    s.viewport = Viewport { w: 800, h: 600, dpr };
    s
}
fn item(id: u64, label: &str, x: i32, y: i32, w: u32, h: u32, generation: u64) -> Candidate {
    Candidate { object_id: id, kind: "button".to_owned(), label: label.to_owned(), x, y, w, h, selected: false, generation }
}

fn builtin(name: &str) -> TrackingAlgorithmConfig {
    TrackingAlgorithmConfig { name: name.to_owned(), version: 1, kind: TrackingAlgorithmKind::Builtin, enabled: true }
}
fn trusted(name: &str, version: u32) -> TrackingAlgorithmConfig {
    TrackingAlgorithmConfig { name: name.to_owned(), version, kind: TrackingAlgorithmKind::TrustedRust, enabled: true }
}
fn tracking_default_with(extra: Vec<TrackingAlgorithmConfig>) -> TrackingConfig {
    let mut algorithms = vec![builtin("last_position"), builtin("constant_velocity")];
    algorithms.extend(extra);
    TrackingConfig { algorithms, default_algorithm: TrackingAlgorithmRefConfig { name: "last_position".to_owned(), version: 1 } }
}

fn feed() -> CandidateFeedConfig {
    CandidateFeedConfig { enabled: true, refresh_ms: 20, max_age_ms: 2_000, timeout_ms: 400, roi: None }
}
fn vision() -> VisionConfig {
    VisionConfig {
        enabled: true,
        refresh_ms: 20,
        timeout_ms: 400,
        max_age_ms: 800,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: vec![VisionTrackConfig { name: GO.to_owned(), label: "Go".to_owned(), icon_px: 9, speed_px_s: 1_200, max_gap_us: 1_000_000, max_error_px: 48 }],
    }
}

/// Trusted predictor returning the measured center plus a fixed offset. A
/// small offset is inside the host max_error_px; the malicious one is far out.
struct OffsetPredictor { dx: i32, dy: i32 }
impl Predictor for OffsetPredictor {
    fn predict(&mut self, history: History, _candidates: &[hyperreactor_kernel::vision::Detection]) -> Option<(i32, i32)> {
        Some((history.last.center().0 + self.dx, history.last.center().1 + self.dy))
    }
}

fn step_track(args: &str) -> Vec<Step> {
    vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "track-call".to_owned(), name: "track".to_owned(), arguments: args.to_owned() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]
}
fn step_done() -> Vec<Step> {
    vec![Step::Event(TransportEvent::Completed { usage: None })]
}

struct TrackWorld {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    transport: ScriptedTransport,
    model: Handle,
}
impl TrackWorld {
    fn new(scripts: Vec<Vec<Step>>, tracking: TrackingConfig, register: &[(&str, u32)]) -> Self {
        Self::new_with_tracks(scripts, tracking, register, Vec::new())
    }
    fn new_with_tracks(scripts: Vec<Vec<Step>>, tracking: TrackingConfig, register: &[(&str, u32)], extra_tracks: Vec<VisionTrackConfig>) -> Self {
        // Both proactive and lazy bindings must map CSS measurements to
        // physical kernel clicks and back to the same viewport position.
        let device = RecordingDevice::new(scene_at(1, 1, 2.0));
        device.set_candidate_items(vec![item(1, "Go", 80, 60, 40, 20, 1)]);
        let frame = tracking_frame(Some((100, 70)), 2.0);
        for _ in 0..400 {
            device.script_capture(frame.clone());
        }
        let device = Arc::new(device);
        let mut config = HostConfig::default();
        config.concurrency.slots = 16;
        for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
            config.security.policy.set(rule, Mode::Off);
        }
        config.tools.candidates = feed();
        let mut configured_vision = vision();
        configured_vision.tracks.extend(extra_tracks);
        config.tools.vision = configured_vision;
        config.tracking = tracking;
        let transport = ScriptedTransport::new(scripts);
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        for (name, version) in register.iter().copied() {
            host.register_tracking_algorithm(name, version, move || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>).expect("trusted factory registers");
        }
        let model_config = model_trigger("caller");
        let model = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(model_config), NOW).expect("model trigger registers");
        Self { host, device, clock, transport, model }
    }
    fn clock_at(&self) -> u64 { self.clock.now() }
    fn tick(&mut self) {
        let now = self.clock.advance(1_000);
        self.host.step(now);
        std::thread::sleep(Duration::from_micros(200));
    }
    fn pump_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..3_000 {
            if done(self) { return true; }
            self.tick();
        }
        done(self)
    }
    fn prime(&mut self) {
        assert!(self.pump_until(|w| w.host.tools().track(GO).is_some()), "vision producer bound the default track");
    }
    fn fire_caller(&mut self, _channel: &str) {
        let now = self.clock.now();
        // The scripted model Trigger uses the wildcard External source; one
        // Event::External starts exactly one round (same as host_llm fixtures).
        self.host.deliver(Event::External, now);
    }
    fn summary(&self) -> String {
        let events = self.host.bus().snapshot(0);
        let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        for e in &events { *counts.entry(e.kind.as_str().to_owned()).or_default() += 1; }
        format!("{:?}; transport_requests={}; rounds={:?}; rejected={:?}; selected={:?}", counts, self.transport.requests().len(), self.host.rounds().len(), self.events("track.algorithm.rejected").iter().map(|e| e.data.clone()).collect::<Vec<_>>(), self.events("track.algorithm.selected").iter().map(|e| e.data.clone()).collect::<Vec<_>>())
    }
    fn vision_materialized_bound_events(&self) -> usize {
        self.events("vision.track_bound").into_iter().filter(|e| e.data["materialized"] == json!(true)).count()
    }
    fn applied(&self) -> usize { self.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectApplied).count() }
    fn dispatched(&self) -> usize { self.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectDispatched).count() }
    fn events(&self, name: &str) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::Other(name.to_owned())).collect()
    }
    fn fire_and_settle(&mut self, channel: &str) {
        self.fire_caller(channel);
        let _ = self.pump_until(|w| w.host.rounds().is_empty());
    }
}

fn model_trigger(_channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "*".to_owned() });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "Use track on the page.".to_owned(), ..Default::default() }];
    config.input.tools.tail = vec!["track".to_owned()];
    config.output.actions = vec!["track".to_owned()];
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Shared;
    // Auto keeps the instance Running after a silent round, so one external
    // event is exactly one scripted model round (no confirmation Grace round).
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn track_schema(tools: &[Value]) -> &Value {
    tools.iter().find(|tool| tool["name"] == "track").expect("track tool in the request catalog")
}

/// Score forecasts against later, independently captured observations. This
/// fixture sends no input and never asks a model to identify the marker.
#[cfg(feature = "browser-host")]
#[test]
#[ignore = "requires Node, playwright-core and an installed local browser"]
fn browser_motion_forecasts_use_fresh_measurements() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use hyperreactor_kernel::{
        adapter::{Device, StdioAdapter, StdioOptions},
        host::{Clock, MonotonicClock},
        tracking::Forecast,
    };

    let channel = std::env::var("HR_MOTION_CHANNEL").unwrap_or_else(|_| "chrome".into());
    let page = include_bytes!("../../browser/motion-fixture.html");
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let clock = Arc::new(MonotonicClock::new());
    let mut cmd = std::process::Command::new("node");
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "../browser/adapter.mjs",
            "--headless",
            "--channel",
            &channel,
        ])
        .args([
            "--url",
            &url,
            "--viewport",
            "320x200",
            "--device-scale-factor",
            "2",
        ]);
    let device = Arc::new(
        StdioAdapter::spawn_command(
            &mut cmd,
            StdioOptions {
                hello_timeout: Duration::from_secs(30),
                ..Default::default()
            },
            clock.now_us(),
        )
        .expect("start the browser adapter"),
    );
    let engine = device.caps().raw["engine"].clone();
    assert_eq!(engine["channel"], channel);
    let mut config = HostConfig::default();
    config.tools.candidates = feed();
    config.tools.vision = vision();
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);

    // Do not assume a fixed screenshot cadence. Freeze predictions at 10 ms
    // intervals now and match only a target within 5 ms of the next capture.
    let mut forecasts = Vec::<(Forecast, Forecast)>::new();
    let mut readers = None;
    let mut ready_us = 0;
    let (mut published, mut bound) = (0, 0);
    let (mut pairs, mut moving, mut projected) = (0, 0, 0);
    let mut errors = [0u64; 3];
    let start = clock.now_us();
    while clock.now_us() - start < 8_000_000 {
        host.step(clock.now_us());
        let stats = host.vision_stats();
        if stats.published == published {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        published = stats.published;
        if bound != stats.track_bound {
            forecasts.clear();
            readers = None;
            bound = stats.track_bound;
        }
        if readers.is_none() {
            let Some(fast) = host.vision_motion_sensor(GO, None) else {
                continue;
            };
            let Some(smooth) = host.vision_motion_sensor(GO, None) else {
                continue;
            };
            readers = Some((fast, smooth.smoothed()));
        }
        let (fast, smooth) = readers.as_mut().unwrap();
        let captured = stats.last_frame_us.unwrap();
        let next: Vec<_> = (1..=24)
            .filter_map(|n| {
                let target = captured + n * 10_000;
                fast.forecast(&host, target)
                    .zip(smooth.forecast(&host, target))
            })
            .collect();
        let issued = clock.now_us();
        if let Some((sample, _)) = next.first() {
            assert_eq!(sample.captured_us, captured);
            assert_eq!(sample.measured.1, 76);
            assert!((44..=172).contains(&sample.measured.0));
            // A screenshot may already be in flight. Do not score it if
            // the earlier prediction was unavailable at capture time.
            if let Some((f, g)) = forecasts
                .iter()
                .filter(|(f, _)| {
                    ready_us < captured && ready_us < f.target_us && f.frame + 1 == sample.frame
                })
                .min_by_key(|(f, _)| f.target_us.abs_diff(captured))
                .filter(|(f, _)| f.target_us.abs_diff(captured) <= 5_000)
            {
                assert_eq!(
                    (f.frame, f.target_us, f.measured),
                    (g.frame, g.target_us, g.measured)
                );
                pairs += 1;
                moving += usize::from(sample.measured != f.measured);
                projected += usize::from(f.predicted != f.measured);
                for (error, guess) in errors
                    .iter_mut()
                    .zip([f.measured, f.predicted, g.predicted])
                {
                    *error += u64::from(sample.measured.0.abs_diff(guess.0));
                }
            }
        }
        forecasts = next;
        ready_us = issued;
    }
    let viewport = host.scene().viewport.unwrap();
    assert_eq!((viewport.w, viewport.h, viewport.dpr), (320, 200, 2.0));
    println!(
        "engine={engine} published={published} pairs={pairs} moving={moving} projected={projected} total_abs_css_px(hold,fast,smooth)={errors:?}"
    );
    let effects = host
        .bus()
        .snapshot(0)
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                EventKind::EffectDispatched | EventKind::EffectApplied
            )
        })
        .count();
    host.shutdown();
    device.shutdown();
    assert_eq!(effects, 0);
    assert!(
        pairs >= 4 && moving > 0 && projected > 0,
        "need observed and predicted motion"
    );
}

#[test]
fn vision_motion_samples_only_the_confirmed_view_without_dispatch_or_rebinding() {
    let mut world = TrackWorld::new(vec![], TrackingConfig::default(), &[]);
    assert!(world.host.vision_motion_sensor(GO, None).is_none());
    world.prime();
    let primary = TrackAlgorithmId::new("last_position", 1);
    let absent = TrackAlgorithmId::new("constant_velocity", 1);
    let before = world.host.vision_stats().clone();
    assert!(world.host.vision_motion_sensor("other", None).is_none());
    assert!(world.host.vision_motion_sensor(GO, Some(&absent)).is_none());
    let mut fast = world.host.vision_motion_sensor(GO, None).unwrap();
    let mut smooth = world.host.vision_motion_sensor(GO, Some(&primary)).unwrap().smoothed();
    assert!(fast.forecast(&world.host, world.clock_at() + 1_000).is_none());
    assert_eq!(&before, world.host.vision_stats());
    assert!(world.pump_until(|w| w.host.vision_stats().published > before.published));
    let target = world.clock_at() + 1_000;
    let after = world.host.vision_stats().clone();
    let estimate = fast.forecast(&world.host, target).expect("two confirmed samples");
    assert_eq!(estimate.measured, (100, 70), "the DPR 2 view stays in CSS pixels");
    assert_eq!(estimate.predicted, estimate.measured);
    assert_eq!(Some(estimate.captured_us), after.last_frame_us);
    assert!(smooth.forecast(&world.host, target).is_none(), "independent first sample");
    assert_eq!(fast.forecast(&world.host, target), Some(estimate));
    assert!(fast.forecast(&world.host, world.clock_at()).is_none());
    assert!(fast.forecast(&world.host, target + 1_000_000).is_none());
    assert_eq!(&after, world.host.vision_stats());
    assert!(world.transport.requests().is_empty());
    assert_eq!((world.applied(), world.dispatched(), world.device.acts().len()), (0, 0, 0));
    assert_eq!(world.vision_materialized_bound_events(), 0);

    // The last Host step is unchanged. Wall-clock expiry still applies.
    world.clock.advance(801_000);
    assert!(world.host.vision_motion_sensor(GO, None).is_none());
    assert!(fast.forecast(&world.host, world.clock_at() + 1_000).is_none());
}

#[test]
fn vision_motion_corrects_a_moving_view_and_requires_current_candidate_evidence() {
    use hyperreactor_kernel::targets::Scene;

    let device = Arc::new(RecordingDevice::new(scene_at(1, 1, 2.0)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    let mut cfg = HostConfig::default();
    cfg.tools.vision = vision();
    cfg.tools.candidates.enabled = false;
    let mut host = Host::new(cfg, deps);
    let scene = Scene { namespace: 4, epoch: 1 };
    let supply = |host: &mut Host, x, id| {
        host.tools_mut().set_candidates(&[item(id, "Go", x - 20, 60, 40, 20, 1)], scene, clock.now(), 2.0);
    };
    let next = |host: &mut Host, x| {
        let prior = host.vision_stats().published;
        device.script_capture(tracking_frame(Some((x, 70)), 2.0));
        for _ in 0..1_000 {
            supply(host, x, 1);
            host.step(clock.advance(1_000));
            if host.vision_stats().published > prior {
                return;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        panic!("missing configured observation: {:?}", host.vision_stats());
    };
    next(&mut host, 100);
    let mut sensor = host.vision_motion_sensor(GO, None).expect("configured first frame");
    let mut sparse = host.vision_motion_sensor(GO, None).unwrap();
    assert!(
        sparse
            .forecast_latest_pair(&host, clock.now() + 10_000)
            .is_none()
    );
    assert!(sparse.forecast(&host, clock.now() + 10_000).is_none());
    assert!(sensor.forecast(&host, clock.now() + 10_000).is_none());
    next(&mut host, 108);
    let forward = sensor.forecast(&host, clock.now() + 10_000).expect("moving right");
    assert_eq!(forward.measured, (108, 70));
    assert!(forward.predicted.0 > 108);
    next(&mut host, 104);
    let target = clock.now() + 10_000;
    let back = sensor.forecast(&host, target).expect("moving left");
    assert_eq!(back.measured, (104, 70));
    assert!(back.predicted.0 < 104 && back.residual_px.unwrap().0 < 0);
    // Sparse missed the turn at 108. The last two captures still show a
    // reversal, while using the last two polls would suggest motion right.
    let late = host.vision_motion_sensor(GO, None).unwrap().smoothed();
    let before = host.vision_stats().clone();
    let pair = late.forecast_latest_pair(&host, target).unwrap();
    assert_eq!(pair.measured, back.measured);
    assert_eq!(pair.predicted, back.predicted);
    assert_eq!(pair.residual_px, None);
    assert_eq!(sparse.forecast_latest_pair(&host, target), Some(pair));
    assert!(
        sparse.forecast(&host, target).is_none(),
        "no filter warm-up from one-shot reads"
    );
    assert_eq!(host.vision_stats(), &before);
    supply(&mut host, 104, 2);
    assert!(sensor.forecast(&host, target).is_none(), "same center, different object");
    assert!(late.forecast_latest_pair(&host, target).is_none());
    supply(&mut host, 101, 1);
    assert!(sensor.forecast(&host, target).is_none(), "new listing disagrees with the measured center");
    supply(&mut host, 104, 1);
    assert_eq!(sensor.forecast(&host, target), Some(back));
    assert!(host.tools().publish_view(clock.now(), &vec![0; 200 * 150 * 4]));
    assert!(sensor.forecast(&host, target).is_none(), "newer untracked image in the view pool");
    assert!(late.forecast_latest_pair(&host, target).is_none());
    assert!(host.vision_motion_sensor(GO, None).is_none());
    assert!(device.acts().is_empty());
}

#[test]
fn vision_motion_rechecks_publication_issuer_and_exact_binding_before_another_step() {
    let mut world = TrackWorld::new(vec![], TrackingConfig::default(), &[]);
    world.prime();
    let mut reader = world.host.vision_motion_sensor(GO, None).unwrap();
    assert!(reader.forecast(&world.host, world.clock_at() + 1_000).is_none());
    let first = world.host.vision_stats().published;
    assert!(world.pump_until(|w| w.host.vision_stats().published > first));
    let target = world.clock_at() + 1_000;
    assert!(reader.forecast(&world.host, target).is_some());
    let pool = world.host.tools().view_pool().unwrap();
    let busy = pool.lock().unwrap();
    assert!(reader.forecast(&world.host, target).is_none());
    assert!(reader.forecast_latest_pair(&world.host, target).is_none());
    drop(busy);
    assert!(reader.forecast(&world.host, target).is_some());
    assert!(world.host.set_tracking_algorithm_enabled("last_position", 1, false));
    assert!(reader.forecast(&world.host, target).is_none());
    assert!(world.host.set_tracking_algorithm_enabled("last_position", 1, true));
    assert!(world.host.vision_motion_sensor(GO, None).is_none());
    assert!(world.pump_until(|w| w.host.vision_motion_sensor(GO, None).is_some()));
    let mut fresh = world.host.vision_motion_sensor(GO, None).unwrap();
    assert!(fresh.forecast(&world.host, world.clock_at() + 1_000).is_none());
    let second = world.host.vision_stats().published;
    assert!(world.pump_until(|w| w.host.vision_stats().published > second));
    let target = world.clock_at() + 1_000;
    assert!(reader.forecast(&world.host, target).is_none());
    assert!(fresh.forecast(&world.host, target).is_some());
    assert!(reader.forecast_latest_pair(&world.host, target).is_none());
    assert!(fresh.forecast_latest_pair(&world.host, target).is_some());
    let issuer = world.host.tool_handle("track").unwrap();
    assert!(world.host.kernel_mut().revoke(None, issuer, Rights::VIEW, |_, _, _| true));
    assert!(fresh.forecast(&world.host, target).is_none());
    assert!(fresh.forecast_latest_pair(&world.host, target).is_none());
    assert!(world.host.vision_motion_sensor(GO, None).is_none());
    assert!(world.device.acts().is_empty());
}

#[test]
fn vision_motion_pins_an_existing_variant_and_rejects_a_new_scene_before_pump() {
    let scripts = vec![step_track(r#"{"name":"go","algorithm":"constant_velocity"}"#)];
    let mut world = TrackWorld::new(scripts, TrackingConfig::default(), &[]);
    let variant = TrackAlgorithmId::new("constant_velocity", 1);
    world.prime();
    assert!(world.host.vision_motion_sensor(GO, Some(&variant)).is_none());
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()));
    let mut primary = world.host.vision_motion_sensor(GO, None).unwrap();
    let mut alt = world.host.vision_motion_sensor(GO, Some(&variant)).unwrap();
    assert!(primary.forecast(&world.host, world.clock_at() + 1_000).is_none());
    assert!(alt.forecast(&world.host, world.clock_at() + 1_000).is_none());
    let before = world.host.vision_stats().published;
    assert!(world.pump_until(|w| w.host.vision_stats().published > before));
    let target = world.clock_at() + 1_000;
    assert!(primary.forecast(&world.host, target).is_some());
    assert!(alt.forecast(&world.host, target).is_some());
    assert!(world.host.set_tracking_algorithm_enabled("constant_velocity", 1, false));
    assert!(alt.forecast(&world.host, target).is_none());
    assert!(primary.forecast(&world.host, target).is_some());
    assert_eq!(world.vision_materialized_bound_events(), 1);
    assert_eq!(world.device.acts().len(), 1, "only the scripted model turn dispatched");

    let now = world.clock_at();
    world.device.set_scene(scene_at(1, 2, 2.0));
    world.host.bridge_mut().request_scene(now).unwrap();
    for _ in 0..1_000 {
        world.host.poll_device(now);
        if world.host.scene().revision == 2 { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(world.host.scene().revision, 2);
    assert!(primary.forecast(&world.host, target).is_none());
    assert!(world.host.vision_motion_sensor(GO, None).is_none());
}

#[test]
fn default_catalog_and_default_binding_still_use_only_the_two_legacy_methods() {
    let mut world = TrackWorld::new(vec![step_track(r#"{"name":"go"}"#), step_done()], TrackingConfig::default(), &[]);
    world.prime();
    let primary = world.host.tools().track(GO).unwrap();
    assert_eq!(primary.algorithm(), Some(TrackAlgorithmId::new("last_position", 1)));
    assert_eq!(primary.algorithm_is_live(), true);
    let meta = world.host.tracking_algorithms();
    assert_eq!(meta.len(), 2);
    assert!(meta.iter().all(|entry| entry.kind == PublicKind::Builtin && entry.enabled && entry.available));
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "default track call applied");
    assert_eq!(world.transport.requests().len(), 1, "one fire is one model round: {}", world.summary());
    let request = &world.transport.requests()[0];
    let schema = track_schema(request.tools.as_deref().expect("request carries tools"));
    assert_eq!(schema["parameters"]["properties"]["algorithm"]["enum"], json!(["last_position", "constant_velocity"]));
    assert_eq!(schema["parameters"]["properties"]["method"]["enum"], json!(["last_position", "constant_velocity"]));
    assert_eq!(schema["parameters"]["properties"]["version"]["minimum"], json!(1));
    assert_eq!(schema["parameters"]["properties"]["name"]["pattern"], json!("\\S"));
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].data["track"], json!(GO));
    assert_eq!(selected[0].data["algorithm"], json!({"name":"last_position","version":1}));
    assert_eq!(selected[0].data["materialized"], json!(false));
    let bound: Vec<_> = world.events("vision.track_bound").into_iter().filter(|e| e.data["name"] == json!(GO)).collect();
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].data["algorithm"], json!({"name":"last_position","version":1}));
    let acts = world.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!((acts[0].at.unwrap().x, acts[0].at.unwrap().y), (100.0, 70.0), "the click is the measured candidate center, never a prediction");
    assert_eq!(world.events("track.algorithm.rejected").len(), 0);
}

#[test]
fn a_trusted_rust_algorithm_is_selected_by_scripted_model_output_and_old_bindings_stay_put() {
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1), trusted("evil_jump", 1)]);
    let scripts = vec![
        step_track(r#"{"name":"go","algorithm":"kalman_v1","version":1}"#),
        step_track(r#"{"name":"go","algorithm":"constant_velocity"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
    ];
    let mut world = TrackWorld::new(scripts, tracking, &[("kalman_v1", 1), ("evil_jump", 1)]);
    world.prime();
    world.fire_caller("caller");
    let ok = world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty());
    assert!(ok, "selected trusted algorithm clicked once: {}", world.summary());
    let kalman = TrackAlgorithmId::new("kalman_v1", 1);
    let variant = world.host.tools().track_for_algorithm(GO, &kalman).expect("on-demand new binding");
    assert_eq!(variant.algorithm(), Some(kalman.clone()));
    assert_eq!(variant.algorithm_is_live(), true);
    assert_eq!(variant.position(world.clock_at()), Some((100, 70)));
    assert_eq!(world.host.tools().track(GO).unwrap().algorithm(), Some(TrackAlgorithmId::new("last_position", 1)), "the default primary binding was not mutated");
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].data["algorithm"], json!({"name":"kalman_v1","version":1}));
    assert_eq!(selected[0].data["materialized"], json!(true));
    assert_eq!(world.events("track.algorithm.rejected").len(), 0);
    let schema = track_schema(world.transport.requests()[0].tools.as_deref().expect("request carries tools")).clone();
    let names = schema["parameters"]["properties"]["algorithm"]["enum"].as_array().unwrap();
    assert!(names.contains(&json!("kalman_v1")) && names.contains(&json!("evil_jump")) && names.contains(&json!("last_position")));
    let materialized = world.events("vision.track_bound").into_iter().filter(|e| e.data["materialized"] == json!(true)).count();
    assert_eq!(materialized, 1);
    assert_eq!(world.device.acts().len(), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (100.0, 70.0));

    // Switch to another enabled algorithm for a NEW binding. The old primary
    // and the kalman binding are not modified; the switch affects only the new
    // constant_velocity binding.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 2 && w.host.rounds().is_empty()), "switching algorithm created another binding");
    let cv = TrackAlgorithmId::new("constant_velocity", 1);
    assert_eq!(world.host.tools().track_for_algorithm(GO, &cv).unwrap().algorithm(), Some(cv.clone()));
    assert_eq!(world.host.tools().track_for_algorithm(GO, &kalman).unwrap().algorithm(), Some(kalman.clone()));
    assert_eq!(world.host.tools().track(GO).unwrap().algorithm(), Some(TrackAlgorithmId::new("last_position", 1)));
    assert_eq!(world.events("track.algorithm.selected").last().unwrap().data["materialized"], json!(true));

    // Re-selecting kalman reuses its live binding (no new tracker) and clicks
    // the measured center again.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 3 && w.host.rounds().is_empty()), "re-selected algorithm applied again");
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.last().unwrap().data["algorithm"], json!({"name":"kalman_v1","version":1}));
    assert_eq!(selected.last().unwrap().data["materialized"], json!(false));
    assert_eq!(selected.last().unwrap().data["requested_version"], json!(null));
    assert_eq!(world.device.acts().len(), 3);
    assert_eq!(world.host.tools().track_for_algorithm(GO, &kalman).unwrap().algorithm(), Some(kalman.clone()));
}

#[test]
fn a_malicious_predictor_is_vetoed_by_host_policy_and_never_produces_a_click() {
    let tracking = tracking_default_with(vec![trusted("evil_jump", 1)]);
    let mut world = TrackWorld::new(vec![step_track(r#"{"name":"go","algorithm":"evil_jump"}"#)], tracking, &[]);
    // Register the hostile factory: it predicts 10_000 px away from the
    // measured marker, far outside max_error_px=48.
    world.host.register_tracking_algorithm("evil_jump", 1, || Box::new(OffsetPredictor { dx: 10_000, dy: 10_000 }) as Box<dyn Predictor>).unwrap();
    world.prime();
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.events("track.algorithm.rejected").iter().any(|e| e.data["code"] == json!("target_not_visible")) && w.host.rounds().is_empty()), "host predictor policy vetoed the hostile predictor");
    assert_eq!(world.device.acts().len(), 0, "a prediction never becomes a click coordinate");
    assert_eq!(world.applied(), 0);
    assert_eq!(world.dispatched(), 0);
    let evil = TrackAlgorithmId::new("evil_jump", 1);
    assert!(world.host.tools().track_for_algorithm(GO, &evil).is_none(), "the vetoed predictor was never bound");
    let primary = world.host.tools().track(GO).unwrap();
    assert_eq!(primary.algorithm(), Some(TrackAlgorithmId::new("last_position", 1)));
    assert!(primary.position(world.clock_at()).is_some());
    assert_eq!(world.events("track.algorithm.selected").len(), 0);
}

#[test]
fn unknown_wrong_case_forged_version_disabled_unavailable_and_mixed_selections_have_zero_effect() {
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1), trusted("unregistered_rust", 1)]);
    let scripts = vec![
        step_track(r#"{"name":"go","algorithm":"not_declared"}"#),
        step_track(r#"{"name":"go","algorithm":"Kalman_V1"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1","version":2}"#),
        step_track(r#"{"name":"go","algorithm":"unregistered_rust"}"#),
        step_track(r#"{"name":"go","method":"last_position"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1","method":"last_position"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1","version":0}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
    ];
    let mut world = TrackWorld::new(scripts, tracking, &[("kalman_v1", 1)]);
    world.prime();
    let rejected_counts = |w: &TrackWorld| w.events("track.algorithm.rejected").len();
    // 1-2 unknown name and wrong case are rejected by the live registry.
    for code in ["unknown_algorithm", "unknown_algorithm", "unknown_algorithm", "algorithm_unavailable"] {
        let before = rejected_counts(&world);
        world.fire_caller("caller");
        let got = world.pump_until(|w| w.events("track.algorithm.rejected").len() > before && w.host.rounds().is_empty());
        assert!(got, "expected rejection {code}: {}", world.summary());
        let last = world.events("track.algorithm.rejected").last().expect("audit rejection").data.clone();
        assert_eq!(last["code"], json!(code), "{last}");
    }
    // 5-7 mixed legacy method with name, method+algorithm, version=0 are
    // rejected by the parser/schema before any tool/binding lookup.
    for _ in 0..3 {
        let before = rejected_counts(&world);
        world.fire_and_settle("caller");
        assert_eq!(world.events("track.algorithm.selected").len(), 0);
        assert_eq!(world.device.acts().len(), 0);
        let _ = before;
    }
    // Disabled version: resolve happens before any candidate/binding work.
    assert!(world.host.set_tracking_algorithm_enabled("kalman_v1", 1, false));
    let before = rejected_counts(&world);
    world.fire_caller("caller");
    let _ = world.pump_until(|w| w.events("track.algorithm.rejected").len() > before && w.host.rounds().is_empty());
    let last = world.events("track.algorithm.rejected").last().unwrap().data.clone();
    assert_eq!(last["code"], json!("algorithm_disabled"));
    assert_eq!(world.device.acts().len(), 0, "every refused selection is zero device effect");
    assert_eq!(world.dispatched(), 0);
    assert_eq!(world.events("track.algorithm.selected").len(), 0);
    assert_eq!(world.host.tools().track(GO).unwrap().algorithm(), Some(TrackAlgorithmId::new("last_position", 1)));
}
#[test]
fn formal_tracking_config_validation_and_host_only_trusted_factories() {
    let json_config = |tracking: Value| -> Result<(), Vec<String>> {
        let value = json!({
            "concurrency": {"slots": 16},
            "device": {"url": "https://example.com/"},
            "tools": {"enabled": true},
            "tracking": tracking,
        });
        HostConfig::check(&value.to_string(), 0).map(|_| ()).map_err(|errors| errors.iter().map(ToString::to_string).collect())
    };
    let valid = json!({
        "algorithms": [
            {"name":"last_position", "version":1, "kind":"builtin", "enabled":true},
            {"name":"constant_velocity", "version":1, "kind":"builtin", "enabled":true},
            {"name":"kalman_v1", "version":1, "kind":"trusted_rust", "enabled":true}
        ],
        "default": {"name":"last_position", "version":1}
    });
    json_config(valid).expect("formal third-algorithm declaration validates");
    // Keep the two valid builtins and the valid default in every negative
    // case so errors can only come from the single property under test.
    let with_extra = |extra: Value| -> Value {
        json!({
            "algorithms": [
                {"name":"last_position","version":1,"kind":"builtin","enabled":true},
                {"name":"constant_velocity","version":1,"kind":"builtin","enabled":true},
                extra
            ],
            "default":{"name":"last_position","version":1}
        })
    };
    assert!(json_config(json!({"algorithms": [{"name":"last_position","version":1,"kind":"builtin","enabled":true}], "default":{"name":"missing","version":1}})).is_err(), "unknown default");
    assert!(json_config(json!({"algorithms": [{"name":"last_position","version":1,"kind":"builtin","enabled":false}], "default":{"name":"last_position","version":1}})).is_err(), "disabled default");
    assert!(json_config(json!({"algorithms": [{"name":"last_position","version":1,"kind":"builtin","enabled":true},{"name":"last_position","version":1,"kind":"builtin","enabled":true}], "default":{"name":"last_position","version":1}})).is_err(), "duplicate (name,version)");
    assert!(json_config(with_extra(json!({"name":"teleport","version":1,"kind":"builtin","enabled":true}))).is_err(), "builtin kind limited to the two host methods");
    assert!(json_config(json!({"algorithms": [{"name":"constant_velocity","version":2,"kind":"builtin","enabled":true}], "default":{"name":"constant_velocity","version":2}})).is_err(), "builtin version must be 1");
    let n64 = "b".repeat(64);
    let n65 = "a".repeat(65);
    assert_eq!(n64.len(), 64);
    assert_eq!(n65.len(), 65);
    assert!(json_config(with_extra(json!({"name": n64, "version":1,"kind":"trusted_rust","enabled":true}))).is_ok(), "64-char safe algorithm name is allowed");
    for bad_name in ["", "bad name", "9leading", "with/slash", "-dash", n65.as_str(), "é"] {
        assert!(json_config(with_extra(json!({"name":bad_name,"version":1,"kind":"trusted_rust","enabled":true}))).is_err(), "invalid name {bad_name:?}");
    }
    // Reserved builtin ids cannot be re-declared as trusted_rust: these
    // configurations have valid builtins/default otherwise and would pass if
    // only the kind=builtin rule existed.
    for reserved in ["last_position", "constant_velocity"] {
        let mut algorithms = vec![
            json!({"name":"last_position","version":1,"kind":"builtin","enabled":true}),
            json!({"name":"constant_velocity","version":1,"kind":"builtin","enabled":true}),
        ];
        algorithms.retain(|entry| entry["name"] != json!(reserved));
        algorithms.push(json!({"name":reserved,"version":1,"kind":"trusted_rust","enabled":true}));
        let tracking = json!({"algorithms": algorithms, "default":{"name":"last_position","version":1}});
        assert!(json_config(tracking).is_err(), "reserved builtin id {reserved}@1 must not be declared trusted_rust");
    }
    // A higher trusted_rust version of a builtin name is allowed.
    json_config(with_extra(json!({"name":"last_position","version":2,"kind":"trusted_rust","enabled":true}))).expect("higher version of a builtin name may be trusted_rust");
    assert!(json_config(with_extra(json!({"name":"kalman_v1","version":0,"kind":"trusted_rust","enabled":true}))).is_err(), "version must be positive");
    assert!(json_config(with_extra(json!({"name":"kalman_v1","version":1,"kind":"wasm","enabled":true}))).is_err(), "only builtin/trusted_rust kinds");
    for injected in [json!({"name":"kalman_v1","version":1,"kind":"trusted_rust","enabled":true,"source":"fn predict(){}"}), json!({"name":"kalman_v1","version":1,"kind":"trusted_rust","enabled":true,"factory":"path/to/lib"})] {
        assert!(json_config(with_extra(injected)).is_err(), "JSON cannot inject source/factory fields");
    }

    // JSON only declares metadata. The factory must come from trusted host
    // code; before registration the declared entry is not available/visible.
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1)]);
    let mut world = TrackWorld::new(vec![], tracking, &[]);
    let descriptor = |world: &TrackWorld, name: &str| world.host.tracking_algorithms().into_iter().find(|d| d.name == name).unwrap();
    let declared = descriptor(&world, "kalman_v1");
    assert_eq!((declared.kind, declared.enabled, declared.available), (PublicKind::TrustedRust, true, false));
    assert!(!world.host.tracking_algorithm_names().contains(&"kalman_v1".to_owned()), "unregistered trusted entry is not offered");
    world.host.register_tracking_algorithm("kalman_v1", 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>).expect("trusted host factory attaches");
    let attached = descriptor(&world, "kalman_v1");
    assert!(attached.available && world.host.tracking_algorithm_names().contains(&"kalman_v1".to_owned()));
    assert_eq!(world.host.register_tracking_algorithm("kalman_v1", 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>), Err(RegisterAlgorithmError::AlreadyRegistered));
    assert_eq!(world.host.register_tracking_algorithm("last_position", 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>), Err(RegisterAlgorithmError::BuiltinConflict));
    assert_eq!(world.host.register_tracking_algorithm("bad name", 2, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>), Err(RegisterAlgorithmError::InvalidId));
    let n64 = "b".repeat(64);
    let n65 = "a".repeat(65);
    world.host.register_tracking_algorithm(&n64, 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>).expect("64-char host registration is allowed");
    assert_eq!(world.host.register_tracking_algorithm(&n65, 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>), Err(RegisterAlgorithmError::InvalidId), "65-char host registration is rejected");
    assert!(!world.host.tracking_algorithm_names().contains(&n65), "overlong name is never visible");
    assert!(world.host.tracking_algorithm_names().contains(&n64));
    assert_eq!(world.host.register_tracking_algorithm("empty_version", 0, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>), Err(RegisterAlgorithmError::InvalidId));
    // Host code may also publish an undeclared trusted id (JSON is not needed to inject code).
    world.host.register_tracking_algorithm("ad_hoc_v1", 1, || Box::new(OffsetPredictor { dx: 1, dy: 0 }) as Box<dyn Predictor>).unwrap();
    let ad_hoc = descriptor(&world, "ad_hoc_v1");
    assert_eq!((ad_hoc.kind, ad_hoc.enabled, ad_hoc.available), (PublicKind::TrustedRust, true, true));
}

#[test]
fn missing_hid_view_or_run_on_the_model_caller_blocks_the_track_before_any_selection() {
    for right in [Rights::HID, Rights::VIEW, Rights::RUN] {
        let mut world = TrackWorld::new(vec![step_track(r#"{"name":"go","algorithm":"constant_velocity"}"#)], TrackingConfig::default(), &[]);
        world.prime();
        assert!(world.host.kernel_mut().revoke(None, world.model, right, |_, _, _| true), "revoke {right:?}");
        world.fire_caller("caller");
        let _ = world.pump_until(|w| w.transport.requests().len() >= 1 && w.host.rounds().is_empty());
        assert_eq!(world.device.acts().len(), 0, "revoked {right:?} cannot click");
        assert_eq!(world.applied(), 0, "revoked {right:?} has no applied effect");
        assert_eq!(world.events("track.algorithm.selected").len(), 0, "no algorithm selection is accepted for a caller lacking {right:?}");
        assert_eq!(world.tools_primary(), Some(TrackAlgorithmId::new("last_position", 1)));
    }
}

#[allow(dead_code)]
trait TrackWorldExt {
    fn tools_primary(&self) -> Option<TrackAlgorithmId>;
}
impl TrackWorldExt for TrackWorld {
    fn tools_primary(&self) -> Option<TrackAlgorithmId> { self.host.tools().track(GO).and_then(|track| track.algorithm()) }
}

#[test]
fn disabling_removing_or_reselecting_an_algorithm_revokes_old_bindings_but_keeps_other_algorithms_isolated() {
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1), trusted("alt_v1", 1)]);
    let scripts = vec![
        step_track(r#"{"name":"go","algorithm":"alt_v1"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
        step_track(r#"{"name":"go","algorithm":"alt_v1"}"#),
    ];
    let mut world = TrackWorld::new(scripts, tracking, &[("kalman_v1", 1), ("alt_v1", 1)]);
    world.prime();
    let kalman = TrackAlgorithmId::new("kalman_v1", 1);
    let alt = TrackAlgorithmId::new("alt_v1", 1);
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "alt_v1 binding applied");
    let alt_ref = world.host.tools().track_for_algorithm(GO, &alt).expect("alt binding");
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 2 && w.host.rounds().is_empty()), "kalman_v1 binding applied");
    let kal_ref_old = world.host.tools().track_for_algorithm(GO, &kalman).expect("kalman binding");
    assert!(alt_ref.algorithm_is_live() && kal_ref_old.algorithm_is_live());

    // The old binding is currently visible and live. Disabling its algorithm
    // immediately revokes its live token: position(now) is None, so the
    // kernel's guarded Click::resolve/bind path (the same target.visible check
    // exercised by existing tracking/continuous suites) refuses it before any
    // device submission. The state is checked before the next vision frame, so
    // this is the commit-time live check, not a producer cleanup side effect.
    let now = world.clock_at() + 1;
    assert_eq!(kal_ref_old.position(now), Some((100, 70)), "old binding is visible while its algorithm is live");
    assert!(kal_ref_old.algorithm_is_live());
    assert!(world.host.set_tracking_algorithm_enabled("kalman_v1", 1, false));
    assert!(!kal_ref_old.algorithm_is_live(), "disable revoked the old live token before any device submission");
    assert_eq!(kal_ref_old.position(now), None, "a revoked binding cannot be resolved or submitted");
    assert!(alt_ref.algorithm_is_live(), "another algorithm's binding is untouched");
    let acts_before = world.device.acts().len();

    // A new call naming the disabled algorithm is refused with its code.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.events("track.algorithm.rejected").last().is_some_and(|e| e.data["code"] == json!("algorithm_disabled")) && w.host.rounds().is_empty()), "disabled algorithm refused at selection");
    assert_eq!(world.events("track.algorithm.selected").len(), 2, "no selection was accepted for the disabled call");
    assert_eq!(world.device.acts().len(), acts_before);

    // Re-enabling mints a new token: the old reference stays dead, a new
    // binding for the same id works, and alt_v1 stayed live all along.
    assert!(world.host.set_tracking_algorithm_enabled("kalman_v1", 1, true));
    assert!(!kal_ref_old.algorithm_is_live(), "re-enable never revives an old binding");
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 3 && w.host.rounds().is_empty()), "new binding after re-enable applied");
    let kal_ref_new = world.host.tools().track_for_algorithm(GO, &kalman).expect("new live kalman binding");
    assert!(kal_ref_new.algorithm_is_live());
    assert_eq!(kal_ref_new.algorithm(), Some(kalman.clone()));
    assert!(!kal_ref_old.algorithm_is_live() && alt_ref.algorithm_is_live());
    assert_eq!(world.device.acts().len(), 3);

    // Removing alt_v1 invalidates its old binding; new calls cannot select it.
    assert!(world.host.remove_tracking_algorithm("alt_v1", 1));
    assert!(!alt_ref.algorithm_is_live(), "remove revoked alt_v1's old token");
    assert_eq!(alt_ref.position(world.clock_at()), None);
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.events("track.algorithm.rejected").last().is_some_and(|e| e.data["code"] == json!("unknown_algorithm")) && w.host.rounds().is_empty()), "removed algorithm refused as unknown");
    assert_eq!(world.device.acts().len(), 3, "removed algorithm produced no new click");
    assert!(world.host.tools().track_for_algorithm(GO, &kalman).is_some(), "kalman binding remains after alt removal");
    assert_eq!(world.applied(), 3);
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 3);
    assert_eq!(selected.iter().map(|e| e.data["algorithm"]["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>(), vec!["alt_v1", "kalman_v1", "kalman_v1"]);
    assert_eq!(selected[2].data["materialized"], json!(true), "re-enabled algorithm made a NEW binding");
}
#[test]
fn two_triggers_keep_distinct_algorithm_bindings_and_rights_revocation_is_per_caller() {
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1)]);
    let mut world = TrackWorld::new(vec![], tracking, &[("kalman_v1", 1)]);
    world.prime();
    let second = world.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(model_trigger("second")), world.clock_at()).expect("second model trigger");
    let kalman = TrackAlgorithmId::new("kalman_v1", 1);
    let cv = TrackAlgorithmId::new("constant_velocity", 1);
    let now = world.clock_at() + 1;
    let turn_a = world.host.kernel_mut().trigger(world.model, Event::External, now, || true).expect("caller A turn");
    let call_a = world.host.signal_tool("track", &turn_a, json!({"track":"go","algorithm":"kalman_v1"}), now);
    assert!(call_a.is_some(), "caller A reaches the track tool");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "caller A kalman applied");
    let turn_b = world.host.kernel_mut().trigger(second, Event::External, now + 10, || true).expect("caller B turn");
    let call_b = world.host.signal_tool("track", &turn_b, json!({"track":"go","algorithm":"constant_velocity"}), now + 10);
    assert!(call_b.is_some(), "caller B reaches the track tool");
    assert!(world.pump_until(|w| w.applied() == 2 && w.host.rounds().is_empty()), "caller B constant_velocity applied");
    let ref_a = world.host.tools().track_for_algorithm(GO, &kalman).expect("A's kalman binding");
    let ref_b = world.host.tools().track_for_algorithm(GO, &cv).expect("B's constant_velocity binding");
    assert_eq!(ref_a.algorithm(), Some(kalman.clone()));
    assert_eq!(ref_b.algorithm(), Some(cv.clone()));
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 2);
    assert_ne!(selected[0].data["caller"], selected[1].data["caller"], "different authenticated model Triggers");
    assert_eq!(selected[0].data["algorithm"]["name"], json!("kalman_v1"));
    assert_eq!(selected[1].data["algorithm"]["name"], json!("constant_velocity"));
    assert_eq!(world.device.acts().len(), 2);
    world.host.kernel_mut().fail(turn_a);
    world.host.kernel_mut().fail(turn_b);
    // Revoke VIEW from trigger A only. A's next track call fails before any
    // algorithm selection; its old reference also cannot be observed through
    // A's authority, while B's binding remains live and still clicks.
    assert!(world.host.kernel_mut().revoke(None, world.model, Rights::VIEW, |_, _, _| true));
    let now2 = world.clock_at() + 20;
    let turn_a2 = world.host.kernel_mut().trigger(world.model, Event::External, now2, || true).expect("caller A turn 2");
    let call_a2 = world.host.signal_tool("track", &turn_a2, json!({"track":"go","algorithm":"kalman_v1"}), now2);
    assert!(call_a2.is_some());
    assert!(world.pump_until(|w| w.host.rounds().is_empty()), "A's revoked call settled");
    assert_eq!(world.device.acts().len(), 2, "revoked caller A produced no new act");
    assert_eq!(world.events("track.algorithm.selected").len(), 2, "revoked A selection was not accepted");
    let turn_b2 = world.host.kernel_mut().trigger(second, Event::External, now2 + 10, || true).expect("caller B turn 2");
    let call_b2 = world.host.signal_tool("track", &turn_b2, json!({"track":"go","algorithm":"constant_velocity"}), now2 + 10);
    assert!(call_b2.is_some());
    assert!(world.pump_until(|w| w.applied() == 3 && w.host.rounds().is_empty()), "caller B still applies");
    assert_eq!(world.device.acts().len(), 3);
    assert!(ref_b.algorithm_is_live(), "B's binding unaffected by A's revocation");
    assert_eq!(world.events("track.algorithm.selected").len(), 3);
    assert_eq!(world.events("track.algorithm.selected")[2].data["caller"], selected[1].data["caller"]);
}


#[test]
fn overlong_algorithm_name_is_rejected_by_parser_before_the_tool_or_registry() {
    let overlong = "a".repeat(65);
    let args = format!("{{\"name\":\"go\",\"algorithm\":\"{overlong}\"}}");
    let mut world = TrackWorld::new(vec![step_track(&args)], TrackingConfig::default(), &[]);
    world.prime();
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.transport.requests().len() >= 1 && w.host.rounds().is_empty()), "{}", world.summary());
    assert_eq!(world.device.acts().len(), 0, "overlong parser selection is zero device effect");
    assert_eq!(world.events("track.algorithm.selected").len(), 0);
    assert_eq!(world.events("track.algorithm.rejected").len(), 0, "parser rejects the overlong name before track_body/registry lookup");
    assert_eq!(world.host.tools().track(GO).unwrap().algorithm(), Some(TrackAlgorithmId::new("last_position", 1)));
    assert_eq!(world.events("vision.track_bound").len(), 1);
}

#[test]
fn disabling_an_on_demand_algorithm_cleans_only_its_active_tracker_and_audits_revocation_once() {
    let tracking = tracking_default_with(vec![trusted("kalman_v1", 1)]);
    let scripts = vec![
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
        step_track(r#"{"name":"go","algorithm":"kalman_v1"}"#),
    ];
    let mut world = TrackWorld::new(scripts, tracking, &[("kalman_v1", 1)]);
    world.prime();
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "kalman binding applied once: {}", world.summary());
    let kalman = TrackAlgorithmId::new("kalman_v1", 1);
    let last = TrackAlgorithmId::new("last_position", 1);
    let old_ref = world.host.tools().track_for_algorithm(GO, &kalman).expect("kalman binding");
    assert!(old_ref.algorithm_is_live());
    assert!(world.host.set_tracking_algorithm_enabled("kalman_v1", 1, false));
    assert!(!old_ref.algorithm_is_live(), "the published reference token is revoked");
    assert_eq!(old_ref.position(world.clock_at()), None);
    assert!(world.pump_until(|w| w.events("vision.track_lost").iter().any(|e| e.data["state"] == json!("AlgorithmRevoked"))), "vision active sees the internal live token die: {}", world.summary());
    for _ in 0..12 { world.tick(); }
    let revoked: Vec<_> = world.events("vision.track_lost").into_iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).collect();
    assert_eq!(revoked.len(), 1, "each revoked tracker emits AlgorithmRevoked exactly once");
    assert_eq!(revoked[0].data["name"], json!(GO));
    assert_eq!(revoked[0].data["algorithm"], json!({"name":"kalman_v1","version":1}));
    assert!(world.host.tools().track_for_algorithm(GO, &kalman).is_none(), "the dead variant was unbound from tools");
    let primary = world.host.tools().track(GO).expect("primary default stays bound");
    assert!(primary.algorithm_is_live(), "the other algorithm is not touched");
    assert_eq!(primary.algorithm(), Some(last.clone()));
    assert!(primary.position(world.clock_at()).is_some());
    assert_eq!(world.device.acts().len(), 1);

    // Re-enable: the old reference never revives; non-default algorithms are
    // not proactively materialized. A fresh explicit call creates a NEW live
    // binding, and the old published reference remains permanently dead.
    assert!(world.host.set_tracking_algorithm_enabled("kalman_v1", 1, true));
    for _ in 0..15 { world.tick(); }
    assert!(!old_ref.algorithm_is_live(), "re-enable mints a new token, old token stays dead");
    assert!(world.host.tools().track_for_algorithm(GO, &kalman).is_none(), "no old binding silently revived");
    assert_eq!(world.events("vision.track_lost").iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).count(), 1, "no repeated revocation");
    assert_eq!(world.device.acts().len(), 1, "re-enable alone causes no device action");
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 2 && w.host.rounds().is_empty()), "new call after re-enable materializes a fresh binding: {}", world.summary());
    let new_ref = world.host.tools().track_for_algorithm(GO, &kalman).expect("new live kalman binding");
    assert!(new_ref.algorithm_is_live());
    assert_eq!(new_ref.algorithm(), Some(kalman.clone()));
    assert!(!old_ref.algorithm_is_live(), "old reference still dead after new binding");
    assert_eq!(new_ref.position(world.clock_at()), Some((100, 70)));
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[1].data["algorithm"], json!({"name":"kalman_v1","version":1}));
    assert_eq!(selected[1].data["materialized"], json!(true));
    assert_eq!(world.vision_materialized_bound_events(), 2, "initial binding plus new post-reenable binding");
    assert_eq!(world.device.acts().len(), 2);
    assert_eq!((world.device.acts()[1].at.unwrap().x, world.device.acts()[1].at.unwrap().y), (100.0, 70.0));
}

#[test]
fn removing_an_algorithm_cleans_its_active_variant_and_keeps_other_algorithms_live() {
    let tracking = tracking_default_with(vec![trusted("alt_v1", 1)]);
    let scripts = vec![step_track(r#"{"name":"go","algorithm":"alt_v1"}"#)];
    let mut world = TrackWorld::new(scripts, tracking, &[("alt_v1", 1)]);
    world.prime();
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "alt_v1 binding applied: {}", world.summary());
    let alt = TrackAlgorithmId::new("alt_v1", 1);
    let last = TrackAlgorithmId::new("last_position", 1);
    let old_ref = world.host.tools().track_for_algorithm(GO, &alt).expect("alt binding");
    assert!(world.host.remove_tracking_algorithm("alt_v1", 1));
    assert!(!old_ref.algorithm_is_live());
    assert!(world.pump_until(|w| w.events("vision.track_lost").iter().any(|e| e.data["state"] == json!("AlgorithmRevoked"))), "removed variant cleaned on the next frame: {}", world.summary());
    for _ in 0..12 { world.tick(); }
    let revoked: Vec<_> = world.events("vision.track_lost").into_iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).collect();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].data["algorithm"], json!({"name":"alt_v1","version":1}));
    assert!(world.host.tools().track_for_algorithm(GO, &alt).is_none());
    let primary = world.host.tools().track(GO).expect("primary survives alt removal");
    assert!(primary.algorithm_is_live());
    assert_eq!(primary.algorithm(), Some(last));
    assert!(primary.position(world.clock_at()).is_some());
    assert_eq!(world.device.acts().len(), 1, "removal cleanup never clicks or changes another algorithm");
    assert_eq!(world.events("vision.track_bound").iter().filter(|e| e.data["algorithm"]["name"] == json!("alt_v1")).count(), 1, "removed alt was never re-bound");
}

#[test]
fn default_disable_cleans_primary_then_reenable_proactively_rebinds_a_new_live_primary() {
    let scripts = vec![step_track(r#"{"name":"go"}"#)];
    let mut world = TrackWorld::new(scripts, TrackingConfig::default(), &[]);
    world.prime();
    let last = TrackAlgorithmId::new("last_position", 1);
    let old_primary = world.host.tools().track(GO).expect("default primary");
    assert!(old_primary.algorithm_is_live());
    assert_eq!(old_primary.algorithm(), Some(last.clone()));
    assert_eq!(world.events("vision.track_bound").len(), 1);
    assert!(world.host.set_tracking_algorithm_enabled("last_position", 1, false));
    assert!(!old_primary.algorithm_is_live(), "published primary token revoked");
    assert!(world.pump_until(|w| w.events("vision.track_lost").iter().any(|e| e.data["state"] == json!("AlgorithmRevoked"))), "vision default active observes its internal token die: {}", world.summary());
    for _ in 0..10 { world.tick(); }
    let revoked: Vec<_> = world.events("vision.track_lost").into_iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).collect();
    assert_eq!(revoked.len(), 1, "default AlgorithmRevoked emitted exactly once");
    assert_eq!(revoked[0].data["name"], json!(GO));
    assert_eq!(revoked[0].data["algorithm"], json!({"name":"last_position","version":1}));
    assert!(world.host.tools().track(GO).is_none(), "the dead default primary was removed from tools");
    assert_eq!(world.device.acts().len(), 0);
    assert_eq!(world.events("vision.track_bound").len(), 1, "while disabled no fresh binding is fabricated");

    // Re-enable: producer proactively binds the default on a future frame
    // using the new registry token, with no model call involved.
    assert!(world.host.set_tracking_algorithm_enabled("last_position", 1, true));
    assert!(world.pump_until(|w| w.host.tools().track(GO).is_some_and(|track| track.algorithm_is_live())), "producer re-binds a fresh live primary after re-enable: {}", world.summary());
    let new_primary = world.host.tools().track(GO).expect("fresh default primary");
    assert!(new_primary.algorithm_is_live());
    assert_eq!(new_primary.algorithm(), Some(last.clone()));
    assert!(!old_primary.algorithm_is_live(), "old default primary token never revives");
    assert_eq!(old_primary.position(world.clock_at()), None);
    assert_eq!(new_primary.position(world.clock_at()), Some((100, 70)));
    for _ in 0..8 { world.tick(); }
    let revoked: Vec<_> = world.events("vision.track_lost").into_iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).collect();
    assert_eq!(revoked.len(), 1, "the fresh live primary is never revoked by stale cleanup");
    let bound: Vec<_> = world.events("vision.track_bound").into_iter().filter(|e| e.data["name"] == json!(GO)).collect();
    assert_eq!(bound.len(), 2, "initial bind plus one proactive re-bind");
    assert_eq!(bound[1].data["algorithm"], json!({"name":"last_position","version":1}));
    assert_eq!(bound[1].data["materialized"], json!(false));
    assert_eq!(world.device.acts().len(), 0, "rebind itself is not a device action");

    // A new model call uses the freshly live primary and clicks the measured
    // center without materializing a duplicate tracker.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "new call uses rebound primary: {}", world.summary());
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].data["algorithm"], json!({"name":"last_position","version":1}));
    assert_eq!(selected[0].data["materialized"], json!(false));
    assert_eq!(world.device.acts().len(), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (100.0, 70.0));

    // Fast disable -> re-enable before the next vision frame: stale cleanup of
    // the old tracker must revoke once but never remove the newly live primary.
    let mut fast = TrackWorld::new(vec![], TrackingConfig::default(), &[]);
    fast.prime();
    let old = fast.host.tools().track(GO).expect("old primary before fast toggle");
    assert!(fast.host.set_tracking_algorithm_enabled("last_position", 1, false));
    assert!(fast.host.set_tracking_algorithm_enabled("last_position", 1, true));
    assert!(fast.pump_until(|w| w.host.tools().track(GO).is_some_and(|track| track.algorithm_is_live()) && w.events("vision.track_lost").iter().any(|e| e.data["state"] == json!("AlgorithmRevoked"))), "fast re-enable settles with a live primary: {}", fast.summary());
    for _ in 0..12 { fast.tick(); }
    let fresh = fast.host.tools().track(GO).expect("fresh live primary after fast toggle");
    assert!(fresh.algorithm_is_live(), "stale cleanup of the old tracker must not unbind the replacement live primary");
    assert_eq!(fresh.algorithm(), Some(last));
    assert!(!old.algorithm_is_live(), "old token stays dead");
    assert_eq!(fast.events("vision.track_lost").iter().filter(|e| e.data["state"] == json!("AlgorithmRevoked")).count(), 1, "old stale active revoked exactly once");
    assert_eq!(fast.events("vision.track_bound").iter().filter(|e| e.data["name"] == json!(GO)).count(), 2, "initial + replacement primary");
}

#[test]
fn legacy_numeric_method_is_pinned_to_builtin_version_one_even_when_trusted_v2_is_registered() {
    let tracking = tracking_default_with(vec![trusted("last_position", 2)]);
    let scripts = vec![
        step_track(r#"{"id":1,"method":"last_position"}"#),
        step_track(r#"{"id":1}"#),
        step_track(r#"{"id":1,"algorithm":"last_position"}"#),
    ];
    let legacy_name = "object:1:last_position";
    let extra = VisionTrackConfig { name: legacy_name.to_owned(), label: "Go".to_owned(), icon_px: 9, speed_px_s: 1_200, max_gap_us: 1_000_000, max_error_px: 48 };
    let mut world = TrackWorld::new_with_tracks(scripts, tracking, &[("last_position", 2)], vec![extra]);
    assert!(world.pump_until(|w| w.host.tools().track(GO).is_some() && w.host.tools().track(legacy_name).is_some()), "both configured names bound their default primary: {}", world.summary());
    let v1 = TrackAlgorithmId::new("last_position", 1);
    let v2 = TrackAlgorithmId::new("last_position", 2);
    let primary = world.host.tools().track(legacy_name).expect("legacy configured primary");
    assert_eq!(primary.algorithm(), Some(v1.clone()), "producer default uses configured tracking.default last_position@1");
    assert!(primary.algorithm_is_live());
    assert!(world.host.tools().track_for_algorithm(legacy_name, &v2).is_none(), "trusted v2 is not bound proactively");
    let metadata = world.host.tracking_algorithms();
    assert!(metadata.iter().any(|d| d.name == "last_position" && d.version == 1 && d.kind == PublicKind::Builtin && d.available));
    assert!(metadata.iter().any(|d| d.name == "last_position" && d.version == 2 && d.kind == PublicKind::TrustedRust && d.available));

    // 1) Legacy closed method (and omitted default method) always pin v1,
    //    even though the same name has an enabled, registered trusted v2 and
    //    v2 would win for a new explicit algorithm selection.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 1 && w.host.rounds().is_empty()), "legacy method applied using builtin v1: {}", world.summary());
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].data["track"], json!(legacy_name));
    assert_eq!(selected[0].data["algorithm"], json!({"name":"last_position","version":1}), "legacy id+method resolves builtin @1, not highest @2");
    assert_eq!(selected[0].data["requested_version"], json!(1), "intents explicitly pins version 1");
    assert_eq!(selected[0].data["materialized"], json!(false));
    assert!(world.host.tools().track_for_algorithm(legacy_name, &v2).is_none(), "legacy method must not materialize trusted v2");
    assert_eq!(world.host.tools().track(legacy_name).unwrap().algorithm(), Some(v1.clone()));
    assert_eq!(world.device.acts().len(), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (100.0, 70.0));

    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 2 && w.host.rounds().is_empty()), "legacy id-only also applied v1: {}", world.summary());
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[1].data["algorithm"], json!({"name":"last_position","version":1}));
    assert_eq!(selected[1].data["requested_version"], json!(1));
    assert_eq!(selected[1].data["materialized"], json!(false));

    // 2) A new explicit algorithm selection without a pin keeps open registry
    //    semantics: it selects the current highest enabled version (trusted v2)
    //    and materializes its own binding; the legacy primary stays at v1.
    world.fire_caller("caller");
    assert!(world.pump_until(|w| w.applied() == 3 && w.host.rounds().is_empty()), "explicit algorithm selection applied current v2: {}", world.summary());
    let selected = world.events("track.algorithm.selected");
    assert_eq!(selected.len(), 3);
    assert_eq!(selected[2].data["algorithm"], json!({"name":"last_position","version":2}), "explicit algorithm without version resolves current highest trusted v2");
    assert_eq!(selected[2].data["requested_version"], json!(null));
    assert_eq!(selected[2].data["materialized"], json!(true));
    let v2_ref = world.host.tools().track_for_algorithm(legacy_name, &v2).expect("explicit v2 binding");
    assert!(v2_ref.algorithm_is_live());
    assert_eq!(v2_ref.algorithm(), Some(v2.clone()));
    assert_eq!(world.host.tools().track(legacy_name).unwrap().algorithm(), Some(v1), "legacy primary is not mutated by explicit v2 binding");
    assert_eq!(world.device.acts().len(), 3);
}

#[test]
fn selected_audit_is_emitted_only_after_the_tracked_stream_starts_not_on_stale_refusal() {
    let mut world = TrackWorld::new(vec![], TrackingConfig::default(), &[]);
    world.prime();
    let primary = world.host.tools().track(GO).expect("live primary");
    assert!(primary.algorithm_is_live());
    let far = world.clock_at() + 2_000_000; // > max_age_ms 800: snapshot is stale
    assert_eq!(primary.position(far), None, "target snapshot is stale at this manual time");
    let turn = world.host.kernel_mut().trigger(world.model, Event::External, far, || true).expect("model caller turn");
    let call = world.host.signal_tool("track", &turn, json!({"track":"go"}), far);
    assert!(call.is_some(), "call reaches the tool Trigger");
    let _ = world.pump_until(|w| w.host.rounds().is_empty());
    assert_eq!(world.device.acts().len(), 0, "stale tracked target refused before any device effect");
    assert_eq!(world.applied(), 0);
    assert_eq!(world.events("track.algorithm.selected").len(), 0, "selected must not be emitted when program_track_click did not start a stream");
    let rejected = world.events("track.algorithm.rejected");
    assert_eq!(rejected.len(), 1, "the selection failure is audited as rejected");
    assert_eq!(rejected[0].data["code"], json!("target_not_visible"));
    assert!(rejected[0].data["reason"].as_str().is_some_and(|reason| reason.contains("not visible")));
    assert_eq!(rejected[0].data["track"], json!(GO));
    assert!(primary.algorithm_is_live(), "the algorithm token itself remains live; only the stale target snapshot failed");
}

#[test]
fn tracking_config_validation_pins_exact_paths_messages_and_ordering() {
    use hyperreactor_kernel::host::config::ConfigError;

    let resolve = |tracking: TrackingConfig| match HostConfig::check(
        &json!({"device": {"url": "about:blank"}, "tracking": tracking}).to_string(),
        0,
    ) {
        Ok((config, _)) => Ok(config),
        Err(errors) => Err(errors),
    };
    let accepted = |tracking: TrackingConfig| match resolve(tracking) {
        Ok(config) => config,
        Err(errors) => panic!("tracking config should be accepted: {errors:?}"),
    };
    let errors = |tracking: TrackingConfig| match resolve(tracking) {
        Ok(_) => panic!("tracking config should be refused"),
        Err(errors) => errors,
    };

    for document in [
        r#"{"device":{"url":"about:blank"}}"#,
        r#"{"device":{"url":"about:blank"},"tracking":{}}"#,
    ] {
        let config = match HostConfig::check(document, 0) {
            Ok((config, _)) => config,
            Err(errors) => panic!("default tracking config should be accepted: {errors:?}"),
        };
        assert_eq!(config.tracking, TrackingConfig::default(), "{document}");
    }

    let minimal = TrackingConfig {
        algorithms: vec![builtin("last_position")],
        default_algorithm: TrackingAlgorithmRefConfig {
            name: "last_position".to_owned(),
            version: 1,
        },
    };
    assert_eq!(accepted(minimal.clone()).tracking, minimal);

    let longest = "b".repeat(64);
    let mut disabled = trusted("disabled_v1", 1);
    disabled.enabled = false;
    let tracking = tracking_default_with(vec![
        trusted(&longest, 1),
        trusted("_a-B9", 1),
        trusted("last_position", 2),
        trusted("max_version", u32::MAX),
        disabled,
    ]);
    assert_eq!(accepted(tracking.clone()).tracking, tracking);

    let too_long = "a".repeat(65);
    for name in [
        "",
        "bad name",
        "9leading",
        "-dash",
        "with/slash",
        "é",
        too_long.as_str(),
    ] {
        assert_eq!(
            errors(tracking_default_with(vec![trusted(name, 1)])),
            [ConfigError::new(
                "tracking.algorithms[2].name",
                "a tracking algorithm name must be a non-empty safe identifier (ASCII letters/digits/_/-, starting with a letter or _, at most 64 characters)"
            )],
            "{name:?}"
        );
    }
    assert_eq!(
        errors(tracking_default_with(vec![trusted("kalman_v1", 0)])),
        [ConfigError::new(
            "tracking.algorithms[2].version",
            "an algorithm version must be a positive integer"
        )]
    );
    let kind_message = "kind=builtin is only valid for last_position and constant_velocity version 1; other algorithms need kind=trusted_rust and a host-registered factory";
    assert_eq!(
        errors(tracking_default_with(vec![builtin("kalman_v1")])),
        [ConfigError::new("tracking.algorithms[2]", kind_message)]
    );
    let mut builtin_v2 = builtin("last_position");
    builtin_v2.version = 2;
    assert_eq!(
        errors(tracking_default_with(vec![builtin_v2])),
        [ConfigError::new("tracking.algorithms[2]", kind_message)]
    );
    for reserved in ["last_position", "constant_velocity"] {
        let mut algorithms = vec![builtin("last_position"), builtin("constant_velocity")];
        algorithms.retain(|entry| entry.name != reserved);
        algorithms.push(trusted(reserved, 1));
        let tracking = TrackingConfig {
            algorithms,
            default_algorithm: TrackingAlgorithmRefConfig::default(),
        };
        assert_eq!(
            errors(tracking),
            [ConfigError::new(
                "tracking.algorithms[1]",
                "last_position@1 and constant_velocity@1 are reserved builtin ids and must be declared kind=builtin, never trusted_rust; higher versions of those names may be trusted_rust"
            )],
            "{reserved}"
        );
    }
    assert_eq!(
        errors(tracking_default_with(vec![
            trusted("kalman_v1", 1),
            trusted("kalman_v1", 1)
        ])),
        [ConfigError::new(
            "tracking.algorithms[3]",
            "duplicate tracking algorithm (name=kalman_v1, version=1); (name,version) must be unique"
        )]
    );
    assert_eq!(
        errors(tracking_default_with(vec![builtin("last_position")])),
        [ConfigError::new(
            "tracking.algorithms[2]",
            "duplicate tracking algorithm (name=last_position, version=1); (name,version) must be unique"
        )]
    );

    let default_message =
        "the default tracking algorithm must name a safe identifier and a positive version";
    for name in ["", "bad name", "9leading", too_long.as_str()] {
        let tracking = TrackingConfig {
            default_algorithm: TrackingAlgorithmRefConfig {
                name: name.to_owned(),
                version: 1,
            },
            ..TrackingConfig::default()
        };
        assert_eq!(
            errors(tracking),
            [ConfigError::new("tracking.default", default_message)],
            "{name:?}"
        );
    }
    let zero_default = TrackingConfig {
        default_algorithm: TrackingAlgorithmRefConfig {
            name: "last_position".to_owned(),
            version: 0,
        },
        ..TrackingConfig::default()
    };
    assert_eq!(
        errors(zero_default),
        [ConfigError::new("tracking.default", default_message)]
    );
    for (name, version) in [("missing", 1), ("last_position", 2), ("Last_Position", 1)] {
        let tracking = TrackingConfig {
            default_algorithm: TrackingAlgorithmRefConfig {
                name: name.to_owned(),
                version,
            },
            ..TrackingConfig::default()
        };
        assert_eq!(
            errors(tracking),
            [ConfigError::new(
                "tracking.default",
                format!(
                    "default tracking algorithm {name}@{version} is unknown (not declared in tracking.algorithms)"
                )
            )],
            "{name}@{version}"
        );
    }
    let mut disabled_default = TrackingConfig::default();
    disabled_default.algorithms[0].enabled = false;
    assert_eq!(
        errors(disabled_default),
        [ConfigError::new(
            "tracking.default",
            "default tracking algorithm last_position@1 is disabled"
        )]
    );
    let mut trusted_disabled = tracking_default_with(vec![trusted("kalman_v1", 1)]);
    trusted_disabled.algorithms[2].enabled = false;
    trusted_disabled.default_algorithm = TrackingAlgorithmRefConfig {
        name: "kalman_v1".to_owned(),
        version: 1,
    };
    assert_eq!(
        errors(trusted_disabled),
        [ConfigError::new(
            "tracking.default",
            "default tracking algorithm kalman_v1@1 is disabled"
        )]
    );
    let empty = TrackingConfig {
        algorithms: Vec::new(),
        default_algorithm: TrackingAlgorithmRefConfig::default(),
    };
    assert_eq!(
        errors(empty),
        [ConfigError::new(
            "tracking.default",
            "default tracking algorithm last_position@1 is unknown (not declared in tracking.algorithms)"
        )]
    );

    let tracking = TrackingConfig {
        algorithms: vec![
            builtin("last_position"),
            builtin("constant_velocity"),
            TrackingAlgorithmConfig {
                name: "9bad".to_owned(),
                version: 0,
                kind: TrackingAlgorithmKind::Builtin,
                enabled: true,
            },
            trusted("last_position", 1),
        ],
        default_algorithm: TrackingAlgorithmRefConfig {
            name: "last_position".to_owned(),
            version: 2,
        },
    };
    assert_eq!(
        errors(tracking),
        [
            ConfigError::new("tracking.algorithms[2]", kind_message),
            ConfigError::new(
                "tracking.algorithms[2].name",
                "a tracking algorithm name must be a non-empty safe identifier (ASCII letters/digits/_/-, starting with a letter or _, at most 64 characters)"
            ),
            ConfigError::new(
                "tracking.algorithms[2].version",
                "an algorithm version must be a positive integer"
            ),
            ConfigError::new(
                "tracking.algorithms[3]",
                "last_position@1 and constant_velocity@1 are reserved builtin ids and must be declared kind=builtin, never trusted_rust; higher versions of those names may be trusted_rust"
            ),
            ConfigError::new(
                "tracking.algorithms[3]",
                "duplicate tracking algorithm (name=last_position, version=1); (name,version) must be unique"
            ),
            ConfigError::new(
                "tracking.default",
                "default tracking algorithm last_position@2 is unknown (not declared in tracking.algorithms)"
            ),
        ]
    );
}
