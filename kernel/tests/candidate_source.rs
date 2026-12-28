//! T1: production candidate source through the formal Host/DeviceBridge path.
//!
//! Every positive and negative case below enables `tools.candidates` in the
//! host configuration and drives a protocol device (RecordingDevice) through
//! real `candidates` requests/replies. No test calls `set_candidates` here:
//! the only way a snapshot appears is the host's adapter round trip.
use hyperreactor_kernel::{
    Handle, Rights, Ring, Turn,
    adapter::{Candidate, CaptureReply, Caps, Device, DeviceMessage, DeviceRequest, Event as AdapterEvent, EventKind as AdapterEventKind, Failure, Frame, ResponseBody, SceneInfo, Ticket, Viewport},
    contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RpmClass, SourceKind, TargetKind}},
    host::{
        Host, HostDeps, ManualClock,
        assembly,
        config::{CandidateFeedConfig, CandidateRoi, HostConfig, VisionConfig, VisionTrackConfig},
        intent::{Effect, IntentKind, Op, Target, TrackMethod},
        parser::{Event as ParseEvent, FunctionsParser, ParseError},
        program::tools::{ToolState, task_hash},
        testing::{RecordingDevice, scene},
    },
    obs::EventKind,
    roi::Roi,
    security::{Mode, Rule},
    targets::TaskKey,
    transport::{TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NOW: u64 = 2_000_000;

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    caller: Handle,
}

fn scene_at(epoch: u64, revision: u64, dpr: f64) -> SceneInfo {
    let mut s = scene("https://example.com/app", epoch, revision);
    s.viewport = Viewport { w: 800, h: 600, dpr };
    s
}

fn item(id: u64, label: &str, x: i32, y: i32, w: u32, h: u32, generation: u64) -> Candidate {
    Candidate {
        object_id: id,
        kind: "button".to_owned(),
        label: label.to_owned(),
        x, y, w, h,
        selected: false,
        generation,
    }
}

fn feed(enabled: bool) -> CandidateFeedConfig {
    CandidateFeedConfig { enabled, refresh_ms: 10, max_age_ms: 1_000, timeout_ms: 100, roi: None }
}

fn register_caller(host: &mut Host, slot: usize, channel: &str, now: u64) -> Handle {
    let mut cfg = hyperreactor_kernel::contract::TriggerConfig::default();
    cfg.source.kind = SourceKind::External;
    cfg.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    cfg.target.kind = TargetKind::Llm;
    cfg.limits.budget.rpm_class = RpmClass::Shared;
    cfg.limits.expires_at_us = Some(u64::MAX / 2);
    host.register(slot, Ring::Reactor, Rights::ALL, Arc::new(cfg), now)
        .expect("a model caller")
}

impl World {
    fn with_device(device: RecordingDevice, feed: CandidateFeedConfig) -> Self {
        Self::with_device_and_vision(device, feed, VisionConfig::default())
    }

    fn with_device_and_vision(device: RecordingDevice, feed: CandidateFeedConfig, vision: VisionConfig) -> Self {
        let device = Arc::new(device);
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        for rule in [
            Rule::TargetIdentity,
            Rule::HitTestMissing,
            Rule::HitTestFailed,
            Rule::UnidentifiedTarget,
        ] {
            config.security.policy.set(rule, Mode::Off);
        }
        config.tools.candidates = feed;
        config.tools.vision = vision;
        let mut deps = HostDeps::new(device.clone());
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        let caller = register_caller(&mut host, 0, "caller", NOW);
        let mut world = Self { host, device, clock, caller };
        assert!(world.pump_until(|w| w.host.scene().observed), "the host observed the initial scene");
        world
    }

    fn fresh(items: Vec<Candidate>, feed: CandidateFeedConfig) -> Self {
        let device = RecordingDevice::new(scene_at(1, 1, 1.0));
        device.set_candidate_items(items);
        Self::with_device(device, feed)
    }

    fn tick(&mut self, delta_us: u64) {
        let now = self.clock.advance(delta_us);
        self.host.step(now);
    }

    fn pump_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4_000 {
            if done(self) {
                return true;
            }
            self.tick(1_000);
            std::thread::sleep(Duration::from_micros(200));
        }
        done(self)
    }

    fn turn(&mut self) -> Turn {
        self.host
            .kernel_mut()
            .trigger(self.caller, Event::ExternalChannel { channel: "caller".to_owned() }, self.clock.now(), || true)
            .expect("the caller round starts")
    }

    /// Invoke the public `any` tool exactly as the model path does and return
    /// how many device acts exist afterwards.
    fn any(&mut self, args: Value) -> usize {
        let turn = self.turn();
        let now = self.clock.now().saturating_add(1);
        let call = self.host.signal_tool("any", &turn, args, now);
        assert!(call.is_some(), "the call reaches the any tool Trigger");
        assert!(self.pump_until(|w| w.host.rounds().is_empty()), "the tool round settles");
        self.host.kernel_mut().fail(turn);
        self.device.acts().len()
    }

    fn stats_for(&mut self, task: &str) -> hyperreactor_kernel::targets::LedgerStats {
        let region = self.host.scene().viewport_roi().expect("a viewport");
        let age = self.host.candidate_max_age_us();
        // any_set is only read for ledger statistics; no candidate is injected.
        let set = self.host.tools_mut().any_set(region, age);
        set.ledger_stats(TaskKey { scope: 0, id: task_hash(task) })
    }

    fn events(&self, name: &str) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::Other(name.to_owned()))
            .collect()
    }
}

#[test]
fn an_adapter_reply_publishes_a_snapshot_and_any_clicks_the_member_once() {
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1), item(2, "Stop", 300, 200, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()), "a production snapshot was published");
    let snapshot = world.host.tools().candidates().expect("snapshot");
    assert_eq!(snapshot.version, 1);
    assert_eq!(snapshot.items.len(), 2);
    assert_eq!(snapshot.members.len(), 2);
    assert_eq!((snapshot.scene.namespace, snapshot.scene.epoch), (1, 1));
    assert_eq!((snapshot.revision, snapshot.dpr), (1, 1.0));
    assert_eq!(snapshot.origin, hyperreactor_kernel::host::program::tools::CandidateOrigin::AdapterDom);
    assert_eq!(snapshot.request, 1);
    assert_eq!(snapshot.issuer, world.host.tool_handle("any"));
    assert!(snapshot.captured_us >= NOW && snapshot.captured_us <= world.host.now(), "capture time comes from the adapter reply and is on the host timeline");
    assert_eq!(snapshot.roi, Some(hyperreactor_kernel::adapter::Rect { x: 0, y: 0, width: 800, height: 600 }));
    assert_eq!(snapshot.request, 1, "the request sequence is on the snapshot");
    let requests: Vec<_> = world.device.requests().into_iter().filter(|(_, r, _)| matches!(r, DeviceRequest::Candidates { .. })).collect();
    assert_eq!(requests.len(), 1);
    let DeviceRequest::Candidates { roi } = &requests[0].1 else { unreachable!() };
    assert_eq!(*roi, None, "null ROI lists the whole viewport");
    let stats = world.host.candidate_stats().clone();
    assert_eq!((stats.requests, stats.published, stats.rejected), (1, 1, 0));
    assert_eq!(stats.last_count, 2);
    assert_eq!(stats.last_version, Some(1));
    assert!(stats.last_fetch_us.is_some() && stats.last_age_us.is_some());
    assert_eq!(world.events("candidate.requested").len(), 1);
    assert_eq!(world.events("candidate.published").len(), 1);
    assert_eq!(world.events("candidate.rejected").len(), 0);

    // Positive hit: selector ids [2] picks member 2 at its CSS centre, once.
    assert_eq!(world.any(json!({"task":"t1","count":1,"selector":{"ids":[2]}})), 1);
    let acts = world.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!((acts[0].at.unwrap().x, acts[0].at.unwrap().y), (320.0, 210.0), "id 2 centre, CSS pixels");
    assert_eq!(world.stats_for("t1").consumed, 1);
    assert_eq!(world.stats_for("t1").held, 0);
    // Same task, same member: no second blind or duplicate click.
    assert_eq!(world.any(json!({"task":"t1","count":1,"selector":{"ids":[2]}})), 1);
    assert_eq!(world.stats_for("t1").consumed, 1);
}

#[test]
fn same_id_label_change_and_move_are_new_versions_and_old_selector_is_not_reused() {
    // Long refresh period for this deterministic two-round scenario: the first
    // any call must not run long enough (manual ticks) to issue a refresh for
    // the old items before the test replaces them; otherwise that legitimate
    // in-flight old reply would arrive as version 2 after the device changed.
    let mut cfg = feed(true);
    cfg.refresh_ms = 500;
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1), item(2, "Stop", 300, 200, 40, 20, 1)], cfg);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    let first = world.host.tools().candidates().unwrap();
    assert_eq!(first.version, 1);
    assert_eq!(world.any(json!({"task":"label-1","count":1,"selector":{"label":"Go"}})), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (120.0, 110.0));

    // Round two: the same object id 1 is now labelled Stop and has moved.
    world.device.set_candidate_items(vec![item(1, "Stop", 300, 300, 60, 40, 1), item(2, "Stop", 500, 400, 40, 20, 1)]);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some_and(|s| s.version > first.version)), "a newer version was published");
    let second = world.host.tools().candidates().unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(second.items[0].label, "Stop");
    assert_eq!(second.members[0].bounds, hyperreactor_kernel::roi::Roi::new(300, 300, 60, 40).unwrap());
    assert!(second.request > first.request);

    // The old label no longer matches any member of the new version: no click.
    assert_eq!(world.any(json!({"task":"label-2","count":1,"selector":{"label":"Go"}})), 1, "stale label matched nothing");
    // The same id now selects the moved target at its new centre.
    assert_eq!(world.any(json!({"task":"moved","count":1,"selector":{"ids":[1]}})), 2);
    let moved = world.device.acts();
    let last = moved.last().unwrap();
    assert_eq!((last.at.unwrap().x, last.at.unwrap().y), (330.0, 320.0), "moved centre, CSS pixels");
    assert_eq!(world.stats_for("label-2").consumed, 0);
    assert_eq!(world.stats_for("moved").consumed, 1);
}

#[test]
fn disappear_then_reappear_is_refused_while_absent_and_clicks_once_after_it_returns() {
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    assert_eq!(world.any(json!({"task":"gone","count":1,"selector":{"ids":[1]}})), 1);

    let v = world.host.tools().candidates().unwrap().version;
    world.device.set_candidate_items(Vec::new());
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some_and(|s| s.version > v && s.items.is_empty())), "empty listing published");
    assert_eq!(world.any(json!({"task":"reappear","count":1,"selector":{"ids":[1]}})), 1, "absent target clicks nothing");
    assert_eq!(world.stats_for("reappear").consumed, 0);

    // Same object id, same generation, back after a gap: a new member for the ledger.
    let v = world.host.tools().candidates().unwrap().version;
    world.device.set_candidate_items(vec![item(1, "Go", 150, 120, 40, 20, 1)]);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some_and(|s| s.version > v && s.items.len() == 1)), "reappeared listing published");
    assert_eq!(world.any(json!({"task":"reappear","count":1,"selector":{"ids":[1]}})), 2);
    let acts = world.device.acts();
    assert_eq!((acts[1].at.unwrap().x, acts[1].at.unwrap().y), (170.0, 130.0), "reappeared centre");
    assert_eq!(world.stats_for("reappear").consumed, 1);
}

#[test]
fn dpr_change_republishes_physical_members_and_scales_by_the_reported_ratio() {
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    let first = world.host.tools().candidates().unwrap();
    assert_eq!(first.dpr, 1.0);
    assert_eq!(first.members[0].bounds, hyperreactor_kernel::roi::Roi::new(100, 100, 40, 20).unwrap());

    // The scene moves to epoch 2 with DPR 2 and reports it as an unsolicited scene event.
    world.device.set_scene(scene_at(2, 2, 2.0));
    world.device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 2)]);
    world.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({"type":"event","kind":"scene","epoch":2,"revision":2,"url":"https://example.com/app","title":"Example","foreground":true,"visible":true,"viewport":{"w":800,"h":600,"dpr":2.0}}),
    }));
    assert!(world.pump_until(|w| w.host.scene().epoch == 2 && w.host.tools().candidates().is_some_and(|s| s.scene.epoch == 2)), "new-epoch snapshot published");
    assert!(world.events("candidate.invalidated").iter().any(|e| e.data["reason"] == json!("scene changed")));
    let second = world.host.tools().candidates().unwrap();
    assert_eq!((second.dpr, second.scene.epoch, second.revision), (2.0, 2, 2));
    let bounds = second.members[0].bounds;
    let origin = bounds.desktop(0, 0).unwrap();
    assert_eq!((origin, bounds.dimensions()), ((200, 200), (80, 40)), "CSS box scaled by the DPR of its listing");
    assert_eq!(world.any(json!({"task":"dpr-2","count":1,"selector":{"ids":[1]}})), 1);
    let act = world.device.acts().pop().unwrap();
    assert_eq!((act.epoch, act.at.unwrap().x, act.at.unwrap().y), (2, 120.0, 110.0), "click converted back to viewport CSS pixels");
    assert_eq!(world.stats_for("dpr-2").consumed, 1);
}

#[test]
fn roi_shrinks_the_request_and_a_reply_outside_the_authorized_roi_is_refused() {
    let mut cfg = feed(true);
    let roi = CandidateRoi { x: 0, y: 0, width: 200, height: 150 };
    cfg.roi = Some(roi);
    // The simulated device ignores the request and also returns a candidate outside it.
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1), item(2, "Far", 500, 400, 40, 20, 1)], cfg);
    assert!(world.pump_until(|w| w.host.candidate_stats().rejected >= 1));
    let request = world.device.requests().into_iter().find_map(|(_, r, _)| match r { DeviceRequest::Candidates { roi } => Some(roi), _ => None }).unwrap();
    assert_eq!(request, Some(hyperreactor_kernel::adapter::Rect { x: 0, y: 0, width: 200, height: 150 }));
    assert!(world.host.tools().candidates().is_none(), "a reply outside the authorized ROI is not published");
    assert_eq!(world.host.candidate_stats().last_reject_code, Some("bad_geometry"));
    assert_eq!(world.any(json!({"task":"roi-1","count":1,"selector":{"ids":[1]}})), 0, "no usable snapshot => zero blind click");

    // A reply that respects the requested ROI is published with that scope.
    let v = world.host.candidate_stats().requests;
    world.device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()), "in-ROI listing accepted");
    let snapshot = world.host.tools().candidates().unwrap();
    assert_eq!(snapshot.roi, Some(hyperreactor_kernel::adapter::Rect { x: 0, y: 0, width: 200, height: 150 }));
    assert_eq!(snapshot.items.len(), 1);
    assert!(world.host.candidate_stats().requests > v);
    assert_eq!(world.any(json!({"task":"roi-ok","count":1,"selector":{"ids":[1]}})), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (120.0, 110.0));
}

#[test]
fn missing_reply_metadata_is_refused_and_recovery_requires_a_real_listing() {
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    device.set_candidate_metadata(false);
    let mut world = World::with_device(device, feed(true));
    assert!(world.pump_until(|w| w.host.candidate_stats().rejected >= 1));
    assert_eq!(world.host.candidate_stats().last_reject_code, Some("metadata_missing"));
    assert!(world.host.tools().candidates().is_none());
    assert_eq!(world.any(json!({"task":"bare","count":1,"selector":{"ids":[1]}})), 0, "an old items-only reply never authorizes a click");
    assert!(!world.events("candidate.published").iter().any(|_| true));

    // Once the adapter reports the scene metadata a new request succeeds.
    world.device.set_candidate_metadata(true);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()), "metadata-bearing listing published");
    assert_eq!(world.any(json!({"task":"bare","count":1,"selector":{"ids":[1]}})), 1);
    assert_eq!(world.stats_for("bare").consumed, 1);
}

#[test]
fn timeout_then_late_and_superseded_replies_never_replace_the_newer_version() {
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Old", 100, 100, 40, 20, 1)]);
    device.hold_candidates(true);
    let mut cfg = feed(true);
    cfg.timeout_ms = 60;
    let mut world = World::with_device(device, cfg);
    // First request is held. After timeout_ms the host abandons it and asks again.
    assert!(world.pump_until(|w| w.host.candidate_stats().requests >= 2), "timed out and re-requested");
    let held = world.device.held_request_tickets();
    assert_eq!(held.len(), 2, "two outstanding candidate requests: the timed-out one and its successor");
    let (first, second) = (held[0], held[1]);
    assert_eq!(world.host.candidate_stats().abandoned, 1);
    assert_eq!(world.host.candidate_stats().last_reject_code, Some("timeout"));
    assert!(world.host.tools().candidates().is_none(), "nothing usable before a reply");
    assert!(world.events("candidate.rejected").iter().any(|e| e.data["code"] == json!("timeout")));
    assert_eq!(world.any(json!({"task":"late","count":1}), ), 0, "bounded wait, zero blind click");

    // A newer listing (New) answers the second request and becomes the published version.
    world.device.set_candidate_items(vec![item(1, "New", 200, 200, 40, 20, 1)]);
    assert!(world.device.answer_request(second));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    let accepted = world.host.tools().candidates().unwrap();
    assert_eq!((accepted.version, accepted.request, accepted.items[0].label.as_str()), (1, 2, "New"));
    assert_eq!((accepted.items[0].x, accepted.items[0].y), (200, 200));

    // The old request's reply now arrives late with older-looking content. It
    // must not overwrite the newer version, nor count as published.
    world.device.set_candidate_items(vec![item(1, "Stale", 10, 10, 40, 20, 1)]);
    assert!(world.device.answer_request(first));
    assert!(world.pump_until(|w| w.host.candidate_stats().last_reject_code == Some("late_observation")));
    let after = world.host.tools().candidates().unwrap();
    assert_eq!((after.version, after.request, after.items[0].label.as_str()), (1, 2, "New"));
    assert_eq!(world.host.candidate_stats().published, 1);
    assert_eq!(world.host.candidate_stats().rejected, 2, "one timeout and one late reply");
    assert_eq!(world.any(json!({"task":"late","count":1,"selector":{"label":"New"}})), 1);
    assert_eq!((world.device.acts()[0].at.unwrap().x, world.device.acts()[0].at.unwrap().y), (220.0, 210.0));
}

#[test]
fn scene_change_disconnect_and_view_revocation_withdraw_the_snapshot() {
    // (a) Scene change withdraws the snapshot at once and requests a fresh one.
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    world.device.set_scene(scene_at(2, 5, 1.0));
    world.device.set_candidate_items(vec![item(1, "Next", 150, 150, 40, 20, 2)]);
    world.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene, epoch: Some(2), revision: Some(5),
        data: json!({"type":"event","kind":"scene","epoch":2,"revision":5,"url":"https://example.com/next","title":"Next","foreground":true,"visible":true,"viewport":{"w":800,"h":600,"dpr":1.0}}),
    }));
    assert!(world.pump_until(|w| w.host.scene().epoch == 2));
    assert!(world.events("candidate.invalidated").iter().any(|e| e.data["reason"] == json!("scene changed")));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some_and(|s| s.scene.epoch == 2 && s.revision == 5)), "new-scene listing published");
    let fresh = world.host.tools().candidates().unwrap();
    assert_eq!(fresh.items[0].label, "Next");
    assert_eq!(world.any(json!({"task":"scene-2","count":1,"selector":{"label":"Next"}})), 1);

    // (b) Revoke VIEW from the any tool Trigger (the listing issuer): the
    // snapshot is withdrawn, the feed stops, and a call cannot act.
    let any_handle = world.host.tool_handle("any").unwrap();
    assert!(world.host.kernel_mut().revoke(None, any_handle, Rights::VIEW, |_, _, _| true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_none()));
    assert!(world.events("candidate.invalidated").iter().any(|e| e.data["reason"] == json!("candidate issuer lost view or hid")));
    let requests_before = world.host.candidate_stats().requests;
    let acts = world.any(json!({"task":"revoked","count":1,"selector":{"label":"Next"}}));
    assert_eq!(acts, 1, "no new click after VIEW was revoked from the issuer");
    assert_eq!(world.host.candidate_stats().requests, requests_before, "no candidate refresh after revocation");

    // (c) Disconnect: a listing is held outstanding, the device closes, the
    // snapshot is withdrawn and no further request is sent.
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    world.device.hold_candidates(true);
    world.device.set_candidate_items(vec![item(1, "Newer", 200, 200, 40, 20, 1)]);
    let v = world.host.tools().candidates().unwrap().version;
    assert!(world.pump_until(|w| w.host.candidate_stats().requests >= 2), "a refresh request is outstanding");
    world.device.close("adapter exited");
    assert!(world.pump_until(|w| w.host.bridge().is_closed()), "the host saw the closed device");
    assert!(world.pump_until(|w| w.host.tools().candidates().is_none()), "disconnect withdraws the snapshot");
    assert!(world.events("candidate.invalidated").iter().any(|e| e.data["reason"] == json!("device disconnected")));
    let before = world.host.candidate_stats().requests;
    for _ in 0..20 { world.tick(5_000); }
    assert_eq!(world.host.candidate_stats().requests, before, "no refresh on a disconnected device");
    let _ = v;
}

#[test]
fn a_caller_without_view_cannot_use_the_published_snapshot() {
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    let second = register_caller(&mut world.host, 1, "caller-2", world.clock.now());
    assert!(world.host.kernel_mut().revoke(None, second, Rights::VIEW, |_, _, _| true));
    let turn = world.host.kernel_mut().trigger(second, Event::ExternalChannel { channel: "caller-2".to_owned() }, world.clock.now(), || true).unwrap();
    let call = world.host.signal_tool("any", &turn, json!({"task":"isolated","count":1,"selector":{"ids":[1]}}), world.clock.now() + 1);
    assert!(call.is_some());
    assert!(world.pump_until(|w| w.host.rounds().is_empty()));
    world.host.kernel_mut().fail(turn);
    assert_eq!(world.device.acts().len(), 0, "a caller without VIEW cannot use the shared snapshot");
    let aborted = world.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted && e.data["reason"] == json!("the caller lacks view or hid")).count();
    assert_eq!(aborted, 1);
    // The authorized caller can still use the same snapshot once.
    assert_eq!(world.any(json!({"task":"allowed","count":1,"selector":{"ids":[1]}})), 1);
    assert_eq!(world.stats_for("allowed").consumed, 1);
}

/// Encode one 200x150 RGB frame; optionally a 9x9 red icon block centred at
/// (cx, cy). JPEG is the real adapter capture format and goes through the
/// host's production decoder and view pool.
fn frame_jpeg(cx: Option<(i32, i32)>) -> CaptureReply {
    use jpeg_encoder::{ColorType, Encoder};
    let (w, h) = (200u32, 150u32);
    let mut rgb = vec![0u8; (w * h * 3) as usize];
    for (i, px) in rgb.chunks_exact_mut(3).enumerate() {
        let x = (i as u32) % w;
        let y = (i as u32) / w;
        px[0] = 8 + (x % 8) as u8;
        px[1] = 16 + (y % 8) as u8;
        px[2] = 24;
    }
    if let Some((cx, cy)) = cx {
        for y in (cy - 4)..=(cy + 4) {
            for x in (cx - 4)..=(cx + 4) {
                let at = ((y * w as i32 + x) * 3) as usize;
                rgb[at] = 240;
                rgb[at + 1] = 30;
                rgb[at + 2] = 30;
            }
        }
    }
    let mut bytes = Vec::new();
    Encoder::new(&mut bytes, 98).encode(&rgb, w as u16, h as u16, ColorType::Rgb).unwrap();
    CaptureReply {
        frame: Frame { w, h, format: "jpeg".to_owned(), bytes },
        geometry: None,
        started_us: 0,
        finished_us: 0,
    }
}

#[test]
fn the_adapter_view_producer_publishes_frames_binds_track_and_clicks_once() {
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Go", 80, 60, 40, 20, 1)]);
    for _ in 0..4 { device.script_capture(frame_jpeg(Some((100, 70)))); }
    let vision = VisionConfig {
        enabled: true,
        refresh_ms: 20,
        timeout_ms: 200,
        max_age_ms: 1_000,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: vec![VisionTrackConfig {
            name: "go".to_owned(),
            label: "Go".to_owned(),
            icon_px: 9,
            speed_px_s: 1_200,
            max_gap_us: 1_000_000,
            max_error_px: 48,
        }],
    };
    let mut world = World::with_device_and_vision(device, feed(true), vision);
    assert!(world.pump_until(|w| w.host.tools().track("go").is_some()), "the production view producer bound the track");
    let vs = world.host.vision_stats().clone();
    assert!(vs.published >= 1 && vs.track_bound >= 1, "{vs:?}");
    assert!(vs.last_frame_us.is_some() && vs.last_lock_wait_us.is_some());
    assert_eq!(vs.last_reject_code, None, "{vs:?}");
    // publish_view really put a frame in the ToolState view pool.
    let pool = world.host.tools().view_pool().expect("a view pool");
    let latest = pool.lock().unwrap().latest().expect("a published frame");
    assert_eq!(latest.bounds().dimensions(), (200, 150));
    assert!(latest.captured_us() > 0);
    let bound = world.events("vision.track_bound");
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].data["name"], json!("go"));
    assert_eq!(bound[0].data["object"], json!(1));
    assert_eq!(bound[0].data["center"], json!([100, 70]));
    assert_eq!(world.host.tools().track("go").unwrap().identity().map(|i| (i.object, i.generation)), Some((1, 1)));

    // The public track tool follows the bound reference to a real device act.
    let turn = world.turn();
    let now = world.clock.now().saturating_add(1);
    let (round, _) = world.host.signal_tool("track", &turn, json!({"track":"go"}), now).expect("the bound track is visible");
    assert!(world.pump_until(|w| w.host.rounds().get(round).is_none()), "the track round settles");
    world.host.kernel_mut().fail(turn);
    let acts = world.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, hyperreactor_kernel::adapter::ActOp::Click);
    assert_eq!((acts[0].at.unwrap().x, acts[0].at.unwrap().y), (100.0, 70.0), "track clicks the measured centre");

    // A frame without the icon makes the tracker non-visible (Occluded or
    // terminal); an already-held reference reports no measured position and a
    // new track call cannot produce another click.
    world.device.script_capture(frame_jpeg(None));
    assert!(
        world.pump_until(|w| {
            let now = w.clock.now();
            match w.host.tools().track("go") {
                None => true,
                Some(track) => track.position(now).is_none(),
            }
        }),
        "the vanished target is no longer visible to the tracker"
    );
    let turn = world.turn();
    let now = world.clock.now().saturating_add(1);
    let failed = world.host.signal_tool("track", &turn, json!({"track":"go"}), now);
    if let Some((round, _)) = failed {
        assert!(world.pump_until(|w| w.host.rounds().get(round).is_none()));
    }
    world.host.kernel_mut().fail(turn);
    assert_eq!(world.device.acts().len(), 1, "a lost track clicks nothing");
}

#[test]
fn the_formal_json_config_enables_known_candidate_and_vision_fields() {
    // The operator-facing spelling is the one the configuration accepts:
    // tools.candidates.* and tools.vision.* with no test-only backdoor.
    let value = json!({
        "concurrency": {"slots": 8},
        "tools": {
            "enabled": true,
            "candidates": {
                "enabled": true,
                "refresh_ms": 50,
                "max_age_ms": 500,
                "timeout_ms": 200,
                "roi": {"x": 0, "y": 0, "width": 200, "height": 150}
            },
            "vision": {
                "enabled": true,
                "refresh_ms": 30,
                "timeout_ms": 200,
                "max_age_ms": 500,
                "tracks": [{"name": "go", "label": "Go", "icon_px": 9, "speed_px_s": 1200, "max_gap_us": 1000000, "max_error_px": 48}]
            }
        }
    });
    let config: HostConfig = serde_json::from_value(value).expect("formal JSON config parses");
    assert!(config.tools.candidates.enabled);
    assert_eq!(config.tools.candidates.roi, Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }));
    assert!(config.tools.vision.enabled);
    assert_eq!(config.tools.vision.tracks.len(), 1);
    assert_eq!(config.tools.vision.tracks[0].name, "go");
}
// ---------------------------------------------------------------------------
// r2: wake scheduling, abandoned accounting, ticket cleanup, view pool safety,
// named track model output.
// ---------------------------------------------------------------------------

/// Host::next_wake_us owns the feed timers: with no in-flight request it
/// offers the next refresh, with one in flight it offers the timeout deadline.
#[test]
fn feeds_offer_refresh_and_timeout_deadlines_to_next_wake_us() {
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], feed(true));
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()), "first production snapshot");
    let now = world.clock.now();
    let wake = world.host.next_wake_us().expect("candidate refresh gives the idle loop a deadline");
    assert_eq!(wake, now + 10_000, "idle feed wake is next_due_us = publish time + refresh_ms");

    // Hold the next reply: the pending request's timeout, not the (earlier)
    // refresh period, is the deadline that wakes the loop.
    world.device.hold_candidates(true);
    assert!(world.pump_until(|w| w.host.candidate_stats().requests >= 2), "a second request is outstanding");
    let stats = world.host.candidate_stats().clone();
    let issued = stats.last_request_us.expect("request time recorded");
    let wake = world.host.next_wake_us().expect("pending timeout gives the idle loop a deadline");
    assert_eq!(wake, issued + 100_000, "pending wake is issued_us + timeout_ms, not next_due_us");
    assert_eq!(world.host.bridge().outstanding(), 1, "only the one live candidate ticket is outstanding");

    // Vision capture requests/rules wake the host too (no tracks needed for the
    // capture loop itself). Synthetic RecordingDevice frames are refused as
    // non-JPEG, but the rejection still schedules the next attempt and wake.
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    let vision = VisionConfig { enabled: true, refresh_ms: 20, timeout_ms: 200, max_age_ms: 1_000, roi: None, tracks: Vec::new() };
    let mut vworld = World::with_device_and_vision(device, CandidateFeedConfig::default(), vision);
    assert!(vworld.pump_until(|w| w.host.vision_stats().rejected >= 1), "vision capture ran without any external signal");
    let wake = vworld.host.next_wake_us().expect("vision capture loop gives the idle loop a deadline");
    assert_eq!(wake, vworld.clock.now() + 20_000, "vision wake is the next capture due time");
}

#[test]
fn stopping_with_a_candidate_request_outstanding_accounts_for_the_late_answer_once() {
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    device.hold_candidates(true);
    let mut world = World::with_device(device, feed(true));
    assert!(world.pump_until(|w| !w.device.held_request_tickets().is_empty()));
    let ticket = world.device.held_request_tickets()[0];
    world.host.estop("stop handle");
    assert_eq!(world.host.candidate_stats().abandoned, 1);
    assert!(world.device.answer_request(ticket));
    assert!(world.pump_until(|w| w.host.candidate_stats().answers == 1));
    world.tick(1_000);
    let stats = world.host.candidate_stats();
    assert_eq!((stats.requests, stats.answers, stats.abandoned), (1, 1, 1));
    assert_eq!((stats.published, stats.rejected), (0, 1));
    assert_eq!(stats.last_reject_code, Some("late_observation"));
    assert_eq!(world.events("candidate.rejected").len(), 1);
    assert!(world.host.tools().candidates().is_none());
    assert_eq!(world.host.bridge().outstanding(), 0);
}

/// The real Host::run loop (real monotonic clock, no manual step) refreshes
/// the candidate feed and retries timed-out requests while nobody else wakes it.
#[test]
fn host_run_with_a_real_clock_refreshes_candidates_and_retries_timeouts() {
    // (a) Healthy device: a static scene, no triggers and no outside wake. The
    // only reason the host steps again is the candidate refresh deadline.
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    let mut config = HostConfig::default();
    config.concurrency.slots = 8;
    config.tools.candidates = CandidateFeedConfig { enabled: true, refresh_ms: 20, max_age_ms: 1_000, timeout_ms: 120, roi: None };
    let mut host = Host::new(config, HostDeps::new(Arc::new(device)));
    let stop = host.stop_handle();
    // Stop between requests. Cutting off a healthy device at an arbitrary
    // instant can abandon an outstanding ticket and correctly reject its
    // reply as late. The held-ticket test above exercises that case separately.
    let mut events = host.bus().subscribe();
    let stopper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(650);
        let mut published = 0;
        while published < 5 && Instant::now() < deadline {
            let Some(event) = events.next_timeout(deadline.saturating_duration_since(Instant::now())) else {
                break;
            };
            if event.kind.as_str() == "candidate.published" {
                published += 1;
            }
        }
        stop.stop();
    });
    let started = Instant::now();
    host.run();
    stopper.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(3), "Host::run left on the stop handle");
    let stats = host.candidate_stats().clone();
    assert!(stats.requests >= 5, "the idle loop kept asking for candidates: {stats:?}");
    assert!(stats.published >= 5, "successive snapshots were published without any external wake: {stats:?}");
    assert_eq!(stats.rejected, 0, "{stats:?}");
    assert_eq!(stats.abandoned, 0, "{stats:?}");
    let published = host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::Other("candidate.published".to_owned())).count();
    assert!(published >= 5, "candidate.published events: {published}");

    // (b) Silent device: every request times out; the timeout itself must wake
    // the loop, abandon the ticket and issue a newer request.
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.hold_candidates(true);
    let mut config = HostConfig::default();
    config.concurrency.slots = 8;
    config.tools.candidates = CandidateFeedConfig { enabled: true, refresh_ms: 20, max_age_ms: 1_000, timeout_ms: 50, roi: None };
    let mut host = Host::new(config, HostDeps::new(Arc::new(device)));
    let stop = host.stop_handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(650));
        stop.stop();
    });
    host.run();
    stopper.join().unwrap();
    let stats = host.candidate_stats().clone();
    assert!(stats.requests >= 5, "timed-out requests were retried while the host slept on the timeout deadline: {stats:?}");
    assert!(stats.abandoned >= 4, "{stats:?}");
    assert_eq!(stats.published, 0, "{stats:?}");
    assert_eq!(host.bridge().outstanding(), 0, "estop cleanup forgot the last abandoned ticket");
    let timeouts = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::Other("candidate.rejected".to_owned()) && e.data["code"] == json!("timeout"))
        .count();
    assert!(timeouts >= 4, "candidate.rejected timeout events: {timeouts}");
}

#[test]
fn abandoned_requests_forget_bridge_tickets_and_count_every_drop_reason() {
    let mut cfg = feed(true);
    cfg.timeout_ms = 60;
    let mut world = World::fresh(vec![item(1, "Go", 100, 100, 40, 20, 1)], cfg);
    assert!(world.pump_until(|w| w.host.tools().candidates().is_some()));
    world.device.hold_candidates(true);
    // Three requests are sent while replies are held: the previous two time out.
    assert!(world.pump_until(|w| w.host.candidate_stats().requests >= 3), "timeouts issue newer requests");
    let stats = world.host.candidate_stats().clone();
    assert_eq!(stats.abandoned, stats.requests - stats.answers - 1, "every timed-out request is abandoned exactly once (one reply was published, one request is still pending): {stats:?}");
    assert_eq!(stats.abandoned + stats.answers + 1, stats.requests);
    assert_eq!(stats.rejected, stats.abandoned, "each timeout is one rejection: {stats:?}");
    assert_eq!(world.host.bridge().outstanding(), 1, "timed-out tickets are forgotten; only the live one remains outstanding");

    // Scene change while the third request is still outstanding: abandoning it
    // also releases its bridge ticket, and the feed immediately asks again.
    world.device.set_scene(scene_at(2, 5, 1.0));
    world.device.set_candidate_items(vec![item(1, "Next", 150, 150, 40, 20, 2)]);
    world.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene, epoch: Some(2), revision: Some(5),
        data: json!({"type":"event","kind":"scene","epoch":2,"revision":5,"url":"https://example.com/next","title":"Next","foreground":true,"visible":true,"viewport":{"w":800,"h":600,"dpr":1.0}}),
    }));
    assert!(world.pump_until(|w| w.host.scene().epoch == 2 && w.host.candidate_stats().requests >= 4), "new scene requested a new listing");
    let after = world.host.candidate_stats().clone();
    assert_eq!(after.requests, stats.requests + 1, "the scene change issued a fresh request, not a replay: {after:?}");
    assert_eq!(after.abandoned, stats.abandoned + 1, "the scene change abandoned the outstanding request too: {after:?}");
    assert_eq!(after.abandoned + after.answers + 1, after.requests);
    assert_eq!(world.host.bridge().outstanding(), 1, "only the new request is outstanding after the abandon");
    assert!(world.host.tools().candidates().is_none(), "old snapshot is gone until the new reply is published");
}

#[test]
fn a_view_pool_with_changed_bounds_is_replaced_not_silently_reused() {
    let mut tools = ToolState::new();
    let bounds = Roi::new(0, 0, 4, 3).unwrap();
    let pool = tools.view(bounds).unwrap();
    let pixels = vec![7u8; 4 * 3 * 4];
    assert!(tools.publish_view(1_000, &pixels), "frame fits the 4x3 pool");
    assert_eq!(pool.lock().unwrap().latest().unwrap().bounds(), bounds);
    {
        let reader = pool.lock().unwrap();
        assert!(!tools.publish_view(1_001, &pixels), "publication never waits on a reader");
        assert_eq!(reader.latest().unwrap().captured_us(), 1_000);
    }

    // Same pixel count, different viewport origin (ROI/DPR shift): the pool is
    // rebuilt (a new pool id and no old frame) instead of mapping pixels to the
    // old rectangle.
    let moved = Roi::new(10, 20, 4, 3).unwrap();
    let new_pool = tools.view(moved).unwrap();
    assert!(!Arc::ptr_eq(&pool, &new_pool), "bounds change replaced the pool");
    assert!(new_pool.lock().unwrap().latest().is_none(), "a replaced pool starts without an old frame");
    assert!(tools.publish_view(2_000, &pixels), "same-sized pixels land in the new pool");
    assert_eq!(new_pool.lock().unwrap().latest().unwrap().bounds(), moved);
    assert_eq!(pool.lock().unwrap().latest().unwrap().bounds(), bounds, "old frame stays with the old pool");

    // A size change replaces the pool and refuses pixels of the old size.
    let bigger = Roi::new(0, 0, 5, 3).unwrap();
    let big_pool = tools.view(bigger).unwrap();
    assert!(!tools.publish_view(3_000, &pixels), "wrong-sized pixels are refused, never mis-mapped");
    assert!(big_pool.lock().unwrap().latest().is_none());
    let bigger_pixels = vec![9u8; 5 * 3 * 4];
    assert!(tools.publish_view(3_100, &bigger_pixels));
    assert_eq!(big_pool.lock().unwrap().latest().unwrap().bounds().dimensions(), (5, 3));
}

fn parse_first(arguments: &str) -> Result<IntentKind, ParseError> {
    let mut parser = FunctionsParser::new();
    let mut intents = parser
        .feed(0, &ParseEvent::FunctionArgsDone { call_id: "a".into(), name: "".into(), arguments: arguments.into() })
        .into_result()?;
    assert_eq!(intents.len(), 1);
    Ok(intents.remove(0).kind)
}

#[test]
fn model_track_accepts_a_configured_binding_name_and_keeps_numeric_ids() {
    let named = IntentKind::Effect(Effect::new(Op::Track, Target::TrackName { name: "go".into() }, None, None));
    for command in [r#"{"track":{"name":"go"}}"#, r#"{"track":"go"}"#] {
        assert_eq!(parse_first(command), Ok(named.clone()), "{command}");
    }
    // Numeric object id + method stays the legacy object:<id>:<method> form.
    let legacy = IntentKind::Effect(Effect::new(
        Op::Track,
        Target::Track { id: 1, method: TrackMethod::LastPosition },
        None,
        None,
    ));
    for command in [r#"{"track":{"id":1}}"#, r#"{"track":1}"#] {
        assert_eq!(parse_first(command), Ok(legacy.clone()), "{command}");
    }
    let constant = IntentKind::Effect(Effect::new(
        Op::Track,
        Target::Track { id: 1, method: TrackMethod::ConstantVelocity },
        None,
        None,
    ));
    assert_eq!(parse_first(r#"{"track":{"id":1,"method":"constant_velocity"}}"#), Ok(constant));
    // Mixing the two address forms or an empty/control name is malformed.
    for bad in [
        r#"{"track":{"name":"go","id":1}}"#,
        r#"{"track":{"name":"go","method":"last_position"}}"#,
        r#"{"track":{"name":""}}"#,
        r#"{"track":{"name":7}}"#,
        r#"{"track":{"name":"a\nb"}}"#,
    ] {
        assert!(matches!(parse_first(bad), Err(ParseError::Malformed)), "{bad}");
    }
    // The Functions schema advertises both alternatives to the model.
    let tools = assembly::core_tools();
    let track = tools.iter().find(|tool| tool["name"] == "track").expect("track schema");
    let properties = &track["parameters"]["properties"];
    assert_eq!(properties["name"]["type"], json!("string"));
    assert_eq!(properties["id"]["type"], json!("integer"));
    assert_eq!(properties["method"]["enum"], json!(["last_position", "constant_velocity"]));
    let alternatives = track["parameters"]["anyOf"].as_array().expect("anyOf alternatives");
    assert!(alternatives.iter().any(|rule| rule["required"] == json!(["name"])));
    assert!(alternatives.iter().any(|rule| rule["required"] == json!(["id"])));

    assert_eq!(properties["name"]["maxLength"], json!(8192));
    assert_eq!(properties["name"]["pattern"], json!("\\S"), "the schema requires at least one non-whitespace character");
}

// ---------------------------------------------------------------------------
// r3: cold-start protection for overdue periodic model triggers, late capture
// accounting (N1), blank/control/length track names (N2), and vision active
// state across view bounds replacement (N4).
// ---------------------------------------------------------------------------

const COLD: u64 = 6_000_000;

/// A real scripted-model host whose only trigger is a periodic model Trigger
/// already overdue before its first step (first_ms=100ms, first step at 6s).
/// This is the machine-independent form of Chrome/adapter cold start taking
/// longer than the delivered config's 2800ms first_ms.
fn cold_start_host(device: Arc<RecordingDevice>, timeout_ms: u64) -> Host {
    let mut config = HostConfig::default();
    config.concurrency.slots = 8;
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        config.security.policy.set(rule, Mode::Off);
    }
    config.tools.candidates = CandidateFeedConfig { enabled: true, refresh_ms: 20, max_age_ms: 1_000, timeout_ms, roi: None };
    let transport = ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "cold-any".to_owned(),
            name: "any".to_owned(),
            arguments: r#"{"ids":[1],"count":1}"#.to_owned(),
        }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]);
    let clock = Arc::new(ManualClock::new(COLD));
    let mut deps = HostDeps::new(device);
    deps.model = Some(Arc::new(transport));
    deps.clock = clock;
    let mut host = Host::new(config, deps);
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::Periodic;
    trigger.source.first_ms = Some(100);
    trigger.source.period_ms = Some(5_000);
    trigger.target.kind = TargetKind::Llm;
    trigger.inference.protocol = Protocol::Functions;
    trigger.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "Use any ids [1].".to_owned(), ..Default::default() }];
    trigger.input.tools.tail = vec!["any".to_owned(), "track".to_owned()];
    trigger.output.actions = vec!["any".to_owned(), "track".to_owned()];
    trigger.limits.max_fires = Some(1);
    trigger.limits.expires_at_us = Some(u64::MAX / 2);
    trigger.limits.budget.rpm_class = RpmClass::Reserved;
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), COLD).expect("the cold periodic model trigger registers");
    host
}

#[test]
fn an_overdue_periodic_model_trigger_waits_for_the_initial_candidate_snapshot_before_its_first_any() {
    let device = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
    device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    device.hold_candidates(true);
    let mut host = cold_start_host(device.clone(), 1_000);
    let mut now = COLD;
    let mut issued = false;
    for _ in 0..400 {
        host.step(now);
        if !device.held_request_tickets().is_empty() {
            issued = true;
            break;
        }
        now = now.saturating_add(1_000);
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(issued, "the host observed the scene and requested its first candidate listing");
    assert!(host.candidate_stats().requests >= 1);
    let before = host.bus().snapshot(0);
    assert!(!before.iter().any(|e| e.kind == EventKind::TriggerFired), "the overdue periodic trigger must not fire before it has an observation: {:?}", before.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>());
    assert!(!before.iter().any(|e| e.kind == EventKind::RoundStarted), "no model round was started during the cold-start wait");
    assert!(host.tools().candidates().is_none(), "no snapshot exists while the first listing is held");

    // Release the real listing. The publish happens in poll_device at the next
    // step; only then may the held trigger fire and the scripted any run.
    for ticket in device.held_request_tickets() {
        assert!(device.answer_request(ticket));
    }
    now = now.saturating_add(1_000);
    let mut applied = false;
    for _ in 0..400 {
        host.step(now);
        if host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::EffectApplied) {
            applied = true;
            break;
        }
        now = now.saturating_add(1_000);
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(applied, "the first model round fired after the snapshot and its any click applied");
    let events = host.bus().snapshot(0);
    let publish = events.iter().find(|e| e.kind == EventKind::Other("candidate.published".to_owned())).expect("candidate.published");
    let fired = events.iter().find(|e| e.kind == EventKind::TriggerFired).expect("trigger.fired");
    assert!(publish.seq < fired.seq, "snapshot publish seq {} precedes trigger fire seq {}", publish.seq, fired.seq);
    assert_eq!(host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::EffectApplied).count(), 1);
    assert!(!events.iter().any(|e| e.kind.as_str() == "intent.refused" || e.kind.as_str() == "tool.receipt_unsettled"), "no ConditionFailed first any");
    assert!(!events.iter().any(|e| e.kind == EventKind::RoundAborted));
    let acts = device.acts();
    assert_eq!(acts.len(), 1, "exactly one click from the scripted any");
    assert_eq!((acts[0].at.unwrap().x, acts[0].at.unwrap().y), (120.0, 110.0));
}

#[test]
fn the_periodic_cold_start_hold_is_bounded_by_candidate_timeout_when_no_snapshot_arrives() {
    let device = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
    device.set_candidate_items(vec![item(1, "Go", 100, 100, 40, 20, 1)]);
    device.hold_candidates(true);
    let mut host = cold_start_host(device.clone(), 200);
    let mut now = COLD;
    let mut fired_at = None;
    for _ in 0..500 {
        host.step(now);
        if let Some(event) = host.bus().snapshot(0).into_iter().find(|e| e.kind == EventKind::TriggerFired) {
            fired_at = Some(event.at_us);
            break;
        }
        now = now.saturating_add(1_000);
        std::thread::sleep(Duration::from_micros(200));
    }
    let at = fired_at.expect("the bounded warm-up grace released the overdue trigger");
    assert!(at >= COLD + 200_000, "the overdue trigger is held for at most candidate timeout_ms (200ms), not fired at first step {at}");
    assert_eq!(host.candidate_stats().published, 0, "no snapshot ever arrived");
    // The tool's own internal program (any_click) may start its own round; the
    // periodic Trigger itself must start at most one model round on timeout.
    let periodic_rounds = host.bus().snapshot(0).iter().filter(|e|
        e.kind == EventKind::RoundStarted && e.trigger.is_some_and(|handle| handle.slot() == 0)
    ).count();
    assert!(periodic_rounds <= 1, "periodic trigger started {periodic_rounds} rounds");
}

// ---------------------------------------------------------------------------
// N1: forgotten vision captures still reach the vision accounting.
// ---------------------------------------------------------------------------
struct HoldCaptureDevice {
    inner: Arc<RecordingDevice>,
    hold: AtomicBool,
    fail: AtomicBool,
    held: Mutex<Vec<DeviceMessage>>,
    pass: Mutex<Vec<DeviceMessage>>,
}
impl HoldCaptureDevice {
    fn new(inner: Arc<RecordingDevice>) -> Self {
        Self { inner, hold: AtomicBool::new(false), fail: AtomicBool::new(false), held: Mutex::new(Vec::new()), pass: Mutex::new(Vec::new()) }
    }
    fn held_tickets(&self) -> Vec<Ticket> {
        self.held.lock().unwrap().iter().filter_map(|message| match message {
            DeviceMessage::Response(response) => Some(response.ticket),
            _ => None,
        }).collect()
    }
    /// Release only the tickets named in only; a newer capture that raced into
    /// held stays held.
    fn release_held(&self, fail: bool, only: &[Ticket]) {
        self.fail.store(fail, Ordering::SeqCst);
        let mut released = Vec::new();
        let mut held = self.held.lock().unwrap();
        let mut remaining = Vec::new();
        for message in held.drain(..) {
            let ticket = match &message { DeviceMessage::Response(response) => Some(response.ticket), _ => None };
            if !ticket.is_some_and(|ticket| only.contains(&ticket)) {
                remaining.push(message);
                continue;
            }
            if fail {
                match message {
                    DeviceMessage::Response(mut response) if matches!(response.body, ResponseBody::Capture(_)) => {
                        response.body = ResponseBody::Failed(Failure { code: "late_capture_failed".to_owned(), message: "held capture failed after abandon".to_owned() });
                        released.push(DeviceMessage::Response(response));
                    }
                    other => released.push(other),
                }
            } else {
                released.push(message);
            }
        }
        *held = remaining;
        drop(held);
        self.pass.lock().unwrap().extend(released);
    }
    fn held_len(&self) -> usize {
        self.held.lock().unwrap().len()
    }
}
impl Device for HoldCaptureDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        self.inner.send(request, now_us)
    }
    fn poll(&self) -> Vec<DeviceMessage> {
        // pass is already released (it bypasses hold); only newly produced
        // inner capture and candidate replies are intercepted while hold is set.
        let mut out = std::mem::take(&mut *self.pass.lock().unwrap());
        let fresh = self.inner.poll();
        if !self.hold.load(Ordering::SeqCst) {
            out.extend(fresh);
            return out;
        }
        let mut keep = Vec::new();
        let mut held = self.held.lock().unwrap();
        for message in fresh {
            match &message {
                DeviceMessage::Response(response) if matches!(response.body, ResponseBody::Capture(_) | ResponseBody::Candidates(_)) => held.push(message),
                _ => keep.push(message),
            }
        }
        out.extend(keep);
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

/// Separate capture age from the request timeout. The device has answered,
/// but the reply waits in the pump while the manual clock advances.
fn delayed_view(started_us: u64, elapsed: u64, prior_size: Option<(u32, u32)>) -> Host {
    let inner = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
    let mut capture = frame_jpeg(None);
    capture.started_us = started_us;
    capture.finished_us = started_us;
    inner.script_capture(capture);
    let wrapped = Arc::new(HoldCaptureDevice::new(inner));
    wrapped.hold.store(true, Ordering::SeqCst);
    let mut cfg = HostConfig::default();
    cfg.concurrency.slots = 8;
    cfg.tools.candidates.enabled = false;
    cfg.tools.vision = VisionConfig {
        enabled: true, refresh_ms: 100, timeout_ms: 400, max_age_ms: 50,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: Vec::new(),
    };
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(wrapped.clone());
    deps.clock = clock.clone();
    let mut host = Host::new(cfg, deps);
    let limit = Instant::now() + Duration::from_secs(5);
    while wrapped.held_len() == 0 {
        assert!(Instant::now() < limit, "capture was not requested");
        host.step(NOW);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(host.vision_stats().last_request_us, Some(NOW));
    if let Some((w, h)) = prior_size {
        host.tools_mut().view(Roi::new(0, 0, w, h).unwrap()).unwrap();
        assert!(host.tools().publish_view(NOW - 1, &vec![3; (w * h * 4) as usize]));
    }
    let now = clock.advance(elapsed);
    wrapped.release_held(false, &wrapped.held_tickets());
    while host.vision_stats().answers == 0 {
        assert!(Instant::now() < limit, "held capture did not settle");
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    host
}

/// Hold one view capture at its request instant NOW and return the host, the
/// holding wrapper, the injected manual clock and the capture ticket. The
/// caller chooses the step-entry instant at which the reply is folded and a
/// later reading of the same clock: that gap models the synchronous JPEG
/// decode between the entry now and the post-decode publication check.
fn held_view_for_publication(max_age_ms: u64, started_us: u64, track_expires_at_us: Option<u64>) -> (Host, Arc<HoldCaptureDevice>, Arc<ManualClock>, Ticket) {
    let inner = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
    let mut capture = frame_jpeg(None);
    capture.started_us = started_us;
    capture.finished_us = started_us;
    inner.script_capture(capture);
    let wrapped = Arc::new(HoldCaptureDevice::new(inner));
    wrapped.hold.store(true, Ordering::SeqCst);
    let mut cfg = HostConfig::default();
    cfg.concurrency.slots = 8;
    cfg.tools.candidates.enabled = false;
    cfg.tools.vision = VisionConfig {
        enabled: true, refresh_ms: 100, timeout_ms: 2_000, max_age_ms,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: Vec::new(),
    };
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(wrapped.clone());
    deps.clock = clock.clone();
    let mut host = Host::new(cfg, deps);
    if let Some(expires_at_us) = track_expires_at_us {
        use hyperreactor_kernel::contract::ConfigVersion;
        let track = host.tool_handle("track").unwrap();
        let mut config = (**host.kernel().config(track).unwrap()).clone();
        config.limits.expires_at_us = Some(expires_at_us);
        host.kernel_mut().replace_config(track, Arc::new(config), ConfigVersion::new(2).unwrap(), NOW).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while wrapped.held_len() == 0 {
        assert!(Instant::now() < deadline, "capture was not requested");
        host.step(NOW);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(host.vision_stats().last_request_us, Some(NOW));
    let ticket = wrapped.held_tickets()[0];
    (host, wrapped, clock, ticket)
}

/// Fold the held reply with entry_now as the caller's now while the same
/// injected clock already reads publication_now by the time decode returns.
/// In production the monotonic clock advances during the synchronous decode
/// between those two instants; ManualClock makes that gap deterministic here.
fn fold_held_view(host: &mut Host, wrapped: &Arc<HoldCaptureDevice>, clock: &Arc<ManualClock>, entry_now: u64, publication_now: u64) {
    clock.set(publication_now);
    wrapped.release_held(false, &wrapped.held_tickets());
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.vision_stats().answers == 0 {
        assert!(Instant::now() < deadline, "held capture did not settle");
        host.poll_device(entry_now);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_view_that_expires_during_decode_is_rejected_before_touching_the_pool() {
    for prior in [None, Some((200, 150)), Some((20, 15))] {
        let (mut host, wrapped, clock, ticket) = held_view_for_publication(300, NOW, None);
        if let Some((w, h)) = prior {
            host.tools_mut().view(Roi::new(0, 0, w, h).unwrap()).unwrap();
            assert!(host.tools().publish_view(NOW - 1, &vec![3; (w * h * 4) as usize]));
        }
        // Entry now is 1 us inside the 300_000 us window measured from the
        // valid sample time, but the injected host clock already reads 1 us
        // past it when the synchronous decode returns. Only the pre-decode
        // entry instant would accept this frame.
        fold_held_view(&mut host, &wrapped, &clock, NOW + 299_999, NOW + 300_001);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected), (0, 1), "{prior:?}: {stats:?}");
        assert_eq!(stats.last_reject_code, Some("frame_expired"), "{prior:?}: {stats:?}");
        assert!(stats.last_reject.as_deref().unwrap_or_default().contains("300001 us old"), "{prior:?}: {:?}", stats.last_reject);
        assert!(stats.last_frame_age_us.is_none(), "a rejected frame is not recorded as published: {stats:?}");
        let events = host.bus().snapshot(0);
        let request = events.iter().find(|e| e.kind == EventKind::Other("vision.requested".into())).unwrap();
        let rejection = events.iter().find(|e| e.kind == EventKind::Other("vision.rejected".into())).unwrap();
        assert_eq!(request.data["ticket"], ticket.get());
        assert_eq!(rejection.trigger, host.tool_handle("track"));
        assert_eq!(rejection.data["ticket"], ticket.get());
        assert_eq!(rejection.data["issuer_version"], 1);
        assert_eq!(rejection.data["code"], "frame_expired");
        assert!(!events.iter().any(|e| e.kind == EventKind::Other("vision.frame".into())));
        let latest = host.tools().view_pool().and_then(|p| p.lock().unwrap().latest());
        assert_eq!(latest.map(|f| (f.bounds().dimensions(), f.sequence(), f.captured_us())),
            prior.map(|size| (size, 1, NOW - 1)), "{prior:?}");
    }
}

#[test]
fn a_view_published_after_decode_reports_publication_age_and_accepts_the_exact_limit() {
    for (publication_now, expected_age) in [(NOW + 499_999, 499_999u64), (NOW + 500_000, 500_000)] {
        let (mut host, wrapped, clock, _ticket) = held_view_for_publication(500, NOW, None);
        // Step entry is far inside the window; only the post-decode
        // publication reading reaches the reported (and exact-boundary) age.
        fold_held_view(&mut host, &wrapped, &clock, NOW + 100_000, publication_now);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected, stats.last_frame_age_us), (1, 0, Some(expected_age)), "publication at {publication_now}: {stats:?}");
        let latest = host.tools().view_pool().unwrap().lock().unwrap().latest().unwrap();
        assert_eq!((latest.captured_us(), latest.sequence()), (NOW, 1));
        let frame = host.bus().snapshot(0).into_iter().find(|e| e.kind == EventKind::Other("vision.frame".into())).expect("vision.frame");
        assert_eq!(frame.data["age_us"], json!(expected_age));
        assert_eq!(frame.data["captured_us"], json!(NOW));
    }
}

#[test]
fn missing_or_future_start_times_stay_conservative_when_decode_crosses_the_limit() {
    for started in [0, NOW + 300_000] {
        let (mut host, wrapped, clock, _ticket) = held_view_for_publication(300, started, None);
        // NOW+300_000 is still future at the entry instant NOW+299_999 but
        // already past at the publication clock NOW+300_001. It must not turn
        // into a fresh sample; a missing (0) start falls back the same way to
        // the request's issue time NOW, whose publication age is 300_001 us.
        fold_held_view(&mut host, &wrapped, &clock, NOW + 299_999, NOW + 300_001);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected, stats.last_reject_code), (0, 1, Some("frame_expired")), "started {started}: {stats:?}");
        assert!(stats.last_frame_age_us.is_none(), "started {started}: {stats:?}");
        assert!(stats.last_reject.as_deref().unwrap_or_default().contains("300001 us old"), "started {started}: {:?}", stats.last_reject);
        assert!(host.tools().view_pool().is_none(), "started {started}");
        assert!(!host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::Other("vision.frame".into())), "started {started}");
    }
}

#[test]
fn stop_and_issuer_loss_still_take_priority_over_the_post_decode_age_check() {
    // (a) A stop latched in the same device batch is seen before the decode.
    // The injected clock also makes the frame older than max_age at
    // publication time, yet the reported rejection is issuer_changed.
    {
        let (mut host, wrapped, clock, ticket) = held_view_for_publication(300, NOW, None);
        clock.set(NOW + 300_001);
        let mut batch = std::mem::take(&mut *wrapped.held.lock().unwrap());
        batch.insert(0, DeviceMessage::Estop { reason: "operator stop".to_owned() });
        wrapped.pass.lock().unwrap().extend(batch);
        let deadline = Instant::now() + Duration::from_secs(3);
        while host.vision_stats().answers == 0 {
            assert!(Instant::now() < deadline, "stopped capture reply did not settle");
            host.poll_device(NOW + 299_999);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.is_estopped());
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected), (0, 1), "{stats:?}");
        assert_eq!(stats.last_reject_code, Some("issuer_changed"), "{stats:?}");
        assert!(host.tools().view_pool().is_none());
        let events = host.bus().snapshot(0);
        let rejection = events.iter().find(|e| e.kind == EventKind::Other("vision.rejected".into())).unwrap();
        assert_eq!(rejection.trigger, host.tool_handle("track"));
        assert_eq!(rejection.data["ticket"], ticket.get());
        assert_eq!(rejection.data["issuer_version"], 1);
        assert!(!events.iter().any(|e| e.kind == EventKind::Other("vision.frame".into())));
    }
    // (b) The issuer is live at entry NOW+200_000 (expires at NOW+250_000),
    // while decode moves the injected clock to NOW+300_001. At publication
    // time the issuer has expired and the frame is over the 300_000 us limit;
    // the publication-time authority recheck keeps issuer_changed first.
    {
        let (mut host, wrapped, clock, ticket) = held_view_for_publication(300, NOW, Some(NOW + 250_000));
        fold_held_view(&mut host, &wrapped, &clock, NOW + 200_000, NOW + 300_001);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected), (0, 1), "{stats:?}");
        assert_eq!(stats.last_reject_code, Some("issuer_changed"), "{stats:?}");
        assert!(host.tools().view_pool().is_none());
        let events = host.bus().snapshot(0);
        let rejection = events.iter().find(|e| e.kind == EventKind::Other("vision.rejected".into())).unwrap();
        assert_eq!(rejection.trigger, host.tool_handle("track"));
        assert_eq!(rejection.data["ticket"], ticket.get());
        assert_eq!(rejection.data["issuer_version"], 2);
        assert!(!events.iter().any(|e| e.kind == EventKind::Other("vision.frame".into())));
    }
}
#[test]
fn expired_view_never_creates_replaces_or_advances_the_pool() {
    for prior in [None, Some((200, 150)), Some((20, 15))] {
        let host = delayed_view(NOW, 50_001, prior);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected, stats.last_reject_code), (0, 1, Some("frame_expired")));
        let events = host.bus().snapshot(0);
        let request = events.iter().find(|e| e.kind == EventKind::Other("vision.requested".into())).unwrap();
        let rejection = events.iter().find(|e| e.kind == EventKind::Other("vision.rejected".into())).unwrap();
        assert_eq!(rejection.trigger, host.tool_handle("track"));
        assert_eq!(rejection.data["ticket"], request.data["ticket"]);
        assert_eq!(rejection.data["issuer_version"], 1);
        assert!(!events.iter().any(|e| e.kind == EventKind::Other("vision.frame".into())));
        let latest = host.tools().view_pool().and_then(|p| p.lock().unwrap().latest());
        assert_eq!(latest.map(|f| (f.bounds().dimensions(), f.sequence(), f.captured_us())),
            prior.map(|size| (size, 1, NOW - 1)));
    }
}

#[test]
fn a_missing_or_future_start_time_does_not_make_a_queued_view_fresh() {
    for started in [0, NOW + 900_000] {
        let host = delayed_view(started, 50_001, None);
        assert_eq!(host.vision_stats().last_reject_code, Some("frame_expired"));
        assert!(host.tools().view_pool().is_none());
    }
}

#[test]
fn a_view_at_the_age_limit_publishes_its_exact_capture_time() {
    for (started, elapsed, expected) in [(NOW + 10_000, 60_000, NOW + 10_000), (0, 50_000, NOW)] {
        let host = delayed_view(started, elapsed, None);
        let stats = host.vision_stats();
        assert_eq!((stats.published, stats.rejected, stats.last_frame_age_us), (1, 0, Some(50_000)));
        let latest = host.tools().view_pool().unwrap().lock().unwrap().latest().unwrap();
        assert_eq!((latest.captured_us(), latest.sequence()), (expected, 1));
    }
}

#[test]
fn candidate_and_view_replies_recheck_the_original_live_issuer_before_publication() {
    use hyperreactor_kernel::contract::ConfigVersion;
    for mode in ["live", "revoked", "any_only", "track_only", "rebound", "edited", "paused", "expired", "stop_first", "stop_last"] {
        let inner = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
        inner.set_candidate_items(vec![item(1, "Go", 80, 60, 40, 20, 1)]);
        inner.script_capture(frame_jpeg(Some((100, 70))));
        let wrapped = Arc::new(HoldCaptureDevice::new(inner.clone()));
        wrapped.hold.store(true, Ordering::SeqCst);
        let mut cfg = HostConfig::default();
        cfg.concurrency.slots = 8;
        cfg.tools.candidates = feed(true);
        cfg.tools.vision = VisionConfig {
            enabled: true, refresh_ms: 20, timeout_ms: 200, max_age_ms: 1_000,
            roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
            tracks: Vec::new(),
        };
        let mut deps = HostDeps::new(wrapped.clone());
        deps.clock = Arc::new(ManualClock::new(NOW));
        let mut host = Host::new(cfg, deps);
        let any = host.tool_handle("any").unwrap();
        let track = host.tool_handle("track").unwrap();
        let replace = |host: &mut Host, h: Handle, expires, enabled| {
            let mut config = (**host.kernel().config(h).unwrap()).clone();
            config.limits.expires_at_us = Some(expires);
            config.lifecycle.enabled = enabled;
            host.kernel_mut().replace_config(h, Arc::new(config), ConfigVersion::new(2).unwrap(), NOW).unwrap();
        };
        if mode == "expired" {
            for h in [any, track] { replace(&mut host, h, NOW + 500, true); }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while wrapped.held_len() < 2 {
            assert!(Instant::now() < deadline, "expected both requests: {mode}");
            host.step(NOW);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((host.candidate_stats().requests, host.vision_stats().requests), (1, 1));
        match mode {
            "revoked" | "any_only" | "track_only" => {
                if mode != "track_only" {
                    assert!(host.kernel_mut().revoke(None, any, Rights::VIEW, |_, _, _| true));
                }
                if mode != "any_only" {
                    assert!(host.kernel_mut().revoke(None, track, Rights::HID, |_, _, _| true));
                }
            }
            "rebound" => {
                host.bind_tool_handle("any", track);
                host.bind_tool_handle("track", any);
            }
            "edited" | "paused" => {
                for h in [any, track] { replace(&mut host, h, NOW + 60_000_000, mode == "edited"); }
            }
            _ => {}
        }
        let requests = inner.requests();
        let dom_ticket = requests.iter().find(|(_, r, _)| matches!(r, DeviceRequest::Candidates { .. })).unwrap().0;
        let capture_ticket = requests.iter().find(|(_, r, _)| matches!(r, DeviceRequest::Capture(_))).unwrap().0;
        let stopped = matches!(mode, "stop_first" | "stop_last");
        if stopped {
            // The bridge sees a single batch before Host folds individual
            // replies. Either order must prevent publication in that batch.
            let mut batch = std::mem::take(&mut *wrapped.held.lock().unwrap());
            let index = if mode == "stop_first" { 0 } else { batch.len() };
            batch.insert(index, DeviceMessage::Estop { reason: "operator stop".to_owned() });
            wrapped.pass.lock().unwrap().extend(batch);
        } else {
            wrapped.release_held(false, &[dom_ticket, capture_ticket]);
        }
        // Embedders may drain replies directly, before another step has
        // had a chance to withdraw a producer or expire its pending ticket.
        let deadline = Instant::now() + Duration::from_secs(3);
        while host.candidate_stats().answers == 0 || host.vision_stats().answers == 0 {
            assert!(Instant::now() < deadline, "expected both replies: {mode}");
            host.poll_device(NOW + 500);
            std::thread::sleep(Duration::from_millis(1));
        }
        let dom = host.candidate_stats();
        let vision = host.vision_stats();
        assert_eq!(host.is_estopped(), stopped, "{mode}");
        let dom_ok = matches!(mode, "live" | "track_only");
        let vision_ok = matches!(mode, "live" | "any_only");
        assert_eq!((dom.published, vision.published), (u64::from(dom_ok), u64::from(vision_ok)), "{mode}");
        assert_eq!(host.tools().candidates().is_some(), dom_ok, "{mode}");
        assert_eq!(host.tools().view_pool().is_some(), vision_ok, "{mode}");
        assert_eq!((dom.rejected, vision.rejected), (u64::from(!dom_ok), u64::from(!vision_ok)), "{mode}");
        assert_eq!(dom.last_reject_code, (!dom_ok).then_some("issuer_changed"), "{mode}");
        assert_eq!(vision.last_reject_code, (!vision_ok).then_some("issuer_changed"), "{mode}");
        let events = host.bus().snapshot(0);
        for (name, issuer, ticket, ok) in [
            ("candidate", any, dom_ticket, dom_ok),
            ("vision", track, capture_ticket, vision_ok),
        ] {
            let receipts: Vec<_> = events.iter().filter(|event| {
                event.kind == EventKind::Other(format!("{name}.rejected")) && event.data["code"] == "issuer_changed"
            }).collect();
            assert_eq!(receipts.len(), usize::from(!ok), "{mode} {name}");
            if let Some(receipt) = receipts.first() {
                assert_eq!(receipt.trigger, Some(issuer), "{mode} {name}");
                assert_eq!(receipt.data["ticket"], ticket.get(), "{mode} {name}");
                assert_eq!(receipt.data["issuer_version"], if mode == "expired" { 2 } else { 1 }, "{mode} {name}");
            }
        }
        assert_eq!(host.bridge().outstanding(), 0);
        assert!(inner.acts().is_empty());
    }
}

#[test]
fn late_vision_capture_success_and_failure_are_recorded_as_late_observation_not_silent() {
    for fail in [false, true] {
        let inner = Arc::new(RecordingDevice::new(scene_at(1, 1, 1.0)));
        let wrapped = Arc::new(HoldCaptureDevice::new(inner));
        wrapped.hold.store(true, Ordering::SeqCst);
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        config.tools.vision = VisionConfig { enabled: true, refresh_ms: 10, timeout_ms: 100, max_age_ms: 1_000, roi: None, tracks: Vec::new() };
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(wrapped.clone());
        deps.clock = clock;
        let mut host = Host::new(config, deps);
        let mut now = NOW;
        let mut steps = 0;
        while !(host.scene().observed && host.vision_stats().requests >= 1 && wrapped.held_len() >= 1) && steps < 2_000 {
            now += 1_000;
            host.step(now);
            std::thread::sleep(Duration::from_micros(200));
            steps += 1;
        }
        assert!(host.scene().observed && host.vision_stats().requests >= 1 && wrapped.held_len() >= 1, "vision issued a capture the wrapper holds");
        let issued = host.vision_stats().last_request_us.unwrap();
        let abandoned_tickets = wrapped.held_tickets();
        assert_eq!(abandoned_tickets.len(), 1, "exactly the first capture is held before timeout");
        let timeout_at = issued + 100_000;
        if now < timeout_at {
            now = timeout_at;
            host.step(now);
            std::thread::sleep(Duration::from_micros(300));
        }
        let before_release = host.vision_stats().clone();
        assert_eq!(before_release.answers, 0, "no capture was answered before the late release: {before_release:?}");
        assert_eq!(before_release.abandoned, 1, "the held capture timed out once: {before_release:?}");
        assert_eq!(before_release.requests, 2, "a newer capture is now in flight");
        assert_eq!(before_release.rejected, 1, "the timeout is recorded");
        assert_eq!(before_release.last_reject_code, Some("timeout"));
        assert_eq!(host.bridge().outstanding(), 1, "only the newer capture is outstanding");

        // The payload the device already produced for the forgotten ticket is
        // delivered now (as a success, or wrapped as a late Failed reply). It
        // belongs to abandoned ticket #1; the newer ticket #2 is still held.
        wrapped.release_held(fail, &abandoned_tickets);
        for _ in 0..20 {
            now += 1_000;
            host.step(now);
            std::thread::sleep(Duration::from_micros(300));
        }
        let after = host.vision_stats().clone();
        assert_eq!(after.published, 0, "a late reply for an abandoned capture never publishes a frame");
        assert_eq!(after.answers, 0, "a late reply is not counted as a successful vision answer: {after:?}");
        assert_eq!(after.abandoned, 1, "the late reply does not abandon the newer request");
        assert_eq!(host.bridge().outstanding(), 1, "the newer capture ticket is still the only outstanding one");
        assert_eq!(after.rejected, before_release.rejected + 1, "the late reply is one vision rejection: {after:?}");
        assert_eq!(after.last_reject_code, Some("late_observation"), "the late reply is explicitly observable");
        let detail = after.last_reject.clone().unwrap_or_default();
        if fail {
            assert!(detail.contains("failed after it was abandoned"), "late Failed detail: {detail}");
        } else {
            assert!(detail.contains("succeeded after it was abandoned"), "late success detail: {detail}");
        }
        let late = host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::Other("vision.rejected".to_owned()) && e.data["code"] == json!("late_observation")).count();
        assert_eq!(late, 1, "one vision.rejected late_observation event");
    }
}

// ---------------------------------------------------------------------------
// N2: whitespace-only/control/oversize track names are rejected consistently.
// ---------------------------------------------------------------------------
fn config_with_track_name(name: &str) -> String {
    json!({
        "concurrency": {"slots": 8},
        "device": {"url": "https://example.com/"},
        "tools": {
            "enabled": true,
            "candidates": {"enabled": true, "refresh_ms": 50, "max_age_ms": 500, "timeout_ms": 200},
            "vision": {
                "enabled": true,
                "refresh_ms": 30,
                "timeout_ms": 200,
                "max_age_ms": 500,
                "tracks": [{"name": name, "label": "Go", "icon_px": 9, "speed_px_s": 1200, "max_gap_us": 1000000, "max_error_px": 48}]
            }
        }
    }).to_string()
}

#[test]
fn blank_control_and_oversize_track_names_are_refused_by_the_parser_and_formal_config() {
    for bad in [r#"{"track":{"name":"   "}}"#, r#"{"track":"\t"}"#, r#"{"track":{"name":" \n "}}"#] {
        assert!(matches!(parse_first(bad), Err(ParseError::Malformed)), "whitespace-only track name: {bad}");
    }
    // Non-blank names keep their exact spelling (spaces around content are not silently trimmed away).
    let exact = IntentKind::Effect(Effect::new(Op::Track, Target::TrackName { name: " go ".into() }, None, None));
    assert_eq!(parse_first(r#"{"track":{"name":" go "}}"#), Ok(exact));

    let (_, _) = HostConfig::check(&config_with_track_name("go"), 0).expect("a valid configured track name passes checks");
    for (label, name) in [("blank", "   ".to_owned()), ("tab", "\t".to_owned()), ("newline", "a\nb".to_owned()), ("NUL", "go\0x".replace("0x", "")), ("oversize", "a".repeat(8193))] {
        let text = config_with_track_name(&name);
        assert!(HostConfig::check(&text, 0).is_err(), "config must refuse {label} track name");
    }
    let (checked, _) = HostConfig::check(&config_with_track_name(&"a".repeat(8192)), 0).expect("8192-byte name is at the inclusive limit");
    assert_eq!(checked.tools.vision.tracks[0].name.len(), 8192);
}

// ---------------------------------------------------------------------------
// N4: replacing the view pool bounds also drops/unbinds VisionFeed active.
// ---------------------------------------------------------------------------
#[test]
fn a_view_pool_bounds_change_drops_old_active_trackers_and_rebinds_cleanly() {
    let device = RecordingDevice::new(scene_at(1, 1, 1.0));
    device.set_candidate_items(vec![item(1, "Go", 80, 60, 40, 20, 1)]);
    for _ in 0..8 {
        device.script_capture(frame_jpeg(Some((100, 70))));
    }
    let vision = VisionConfig {
        enabled: true,
        refresh_ms: 20,
        timeout_ms: 400,
        max_age_ms: 1_000,
        roi: Some(CandidateRoi { x: 0, y: 0, width: 200, height: 150 }),
        tracks: vec![VisionTrackConfig { name: "go".to_owned(), label: "Go".to_owned(), icon_px: 9, speed_px_s: 1_200, max_gap_us: 1_000_000, max_error_px: 48 }],
    };
    let mut world = World::with_device_and_vision(device, feed(true), vision);
    assert!(world.pump_until(|w| w.host.tools().track("go").is_some()), "initial active track is bound");
    assert_eq!(world.host.vision_stats().track_bound, 1);
    assert_eq!(world.host.tools().view_pool_bounds(), Some(Roi::new(0, 0, 200, 150).unwrap()));

    // Replace the pool with different bounds behind the host's back (the
    // same ToolState::view call a runtime bounds update makes). ToolState
    // drops its track refs; the next vision frame must also drop VisionFeed's
    // active tracker and rebuild both, never observe the old tracker on a
    // differently shaped pool.
    let _other_pool = world.host.tools_mut().view(Roi::new(300, 10, 50, 50).unwrap()).unwrap();
    assert_eq!(world.host.tools().view_pool_bounds(), Some(Roi::new(300, 10, 50, 50).unwrap()));
    assert!(world.host.tools().track("go").is_none(), "ToolState dropped the binding with the old pool");
    assert!(world.pump_until(|w| w.host.vision_stats().track_bound >= 2), "the producer rebound the track on the restored bounds");
    let resets: Vec<_> = world.events("vision.reset").into_iter().filter(|e| e.data["reason"] == json!("view bounds changed")).collect();
    assert_eq!(resets.len(), 1, "the pool bounds change explicitly reset the vision feed once");
    assert_eq!(world.host.vision_stats().track_lost, 0, "the old active tracker was dropped by the bounds reset, not observed against the new pool");
    assert_eq!(world.host.vision_stats().track_bound, 2);
    assert_eq!(world.host.tools().view_pool_bounds(), Some(Roi::new(0, 0, 200, 150).unwrap()));
    let active = world.host.tools().track("go").expect("fresh binding after reset");
    assert_eq!(active.identity().map(|i| (i.object, i.generation)), Some((1, 1)));
    assert_eq!(world.host.tools().view_pool().unwrap().lock().unwrap().latest().unwrap().bounds(), Roi::new(0, 0, 200, 150).unwrap());
}
