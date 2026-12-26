//! T04 phase 2: the host built-in tool programs and their signal Triggers.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, Candidate},
    contract::{
        TriggerConfig,
        config::{ExternalSpec, RpmClass, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        program::tools::task_hash,
        testing::{RecordingDevice, scene},
    },
    obs::EventKind,
    roi::Roi,
    targets::{Scene, TaskKey},
    tracking::{Method, Policy as TrackPolicy, Tracker},
    triggers::Event,
    vision::Icon,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NOW: u64 = 2_000_000;

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    caller: Handle,
}

impl World {
    fn new() -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let mut config = hyperreactor_kernel::host::config::HostConfig::default();
        config.concurrency.slots = 8;
        // The tool resolves its target through the kernel's ledger, so the
        // adapter reports no element metadata for the click itself. A
        // deployment that keeps the element rules on installs a hit-test hook
        // instead; this case turns the four element rules off.
        for rule in [
            hyperreactor_kernel::security::Rule::TargetIdentity,
            hyperreactor_kernel::security::Rule::HitTestMissing,
            hyperreactor_kernel::security::Rule::HitTestFailed,
            hyperreactor_kernel::security::Rule::UnidentifiedTarget,
        ] {
            config
                .security
                .policy
                .set(rule, hyperreactor_kernel::security::Mode::Off);
        }
        let mut deps = HostDeps::new(device.clone());
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        // A model Trigger stands in for the caller of the tool.
        let mut caller = TriggerConfig::default();
        caller.source.kind = SourceKind::External;
        caller.source.external = Some(ExternalSpec {
            channel: "caller".to_owned(),
        });
        caller.target.kind = TargetKind::Llm;
        caller.limits.budget.rpm_class = RpmClass::Shared;
        caller.limits.expires_at_us = Some(u64::MAX / 2);
        let caller = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(caller), NOW)
            .expect("the caller instance");
        // The tool Triggers took the last two slots.
        assert!(host.tool_handle("any").is_some());
        assert!(host.tool_handle("track").is_some());
        // Wait for the first scene reading: the device pump delivers it.
        for _ in 0..500 {
            if host.scene().observed {
                break;
            }
            host.step(NOW);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        Self {
            host,
            device,
            clock,
            caller,
        }
    }

    fn turn(&mut self) -> hyperreactor_kernel::Turn {
        self.host
            .kernel_mut()
            .trigger(
                self.caller,
                Event::ExternalChannel {
                    channel: "caller".to_owned(),
                },
                self.clock.now(),
                || true,
            )
            .expect("the caller round starts")
    }

    fn step(&mut self) {
        let now = self.clock.advance(1_000);
        self.host.step(now);
    }

    fn candidates(&mut self) {
        let items = vec![
            Candidate {
                object_id: 1,
                kind: "button".to_owned(),
                label: "Go".to_owned(),
                x: 100,
                y: 100,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
            Candidate {
                object_id: 2,
                kind: "button".to_owned(),
                label: "Stop".to_owned(),
                x: 300,
                y: 200,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
        ];
        let scene = Scene {
            namespace: 0,
            epoch: 1,
        };
        self.host
            .tools_mut()
            .set_candidates(&items, scene, self.clock.now(), 1.0);
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }
}

#[test]
fn the_any_tool_clicks_a_member_and_consumes_it_after_the_receipt() {
    let mut world = World::new();
    world.candidates();
    let turn = world.turn();
    let (round, reply) = world
        .host
        .signal_tool("any", &turn, json!({"task": "level-1", "count": 1}), NOW + 1)
        .expect("the tool accepts the call");
    for _ in 0..200 {
        if !world.host.rounds().is_empty() && world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let acts = world.acts();
    assert_eq!(acts.len(), 1, "one member was clicked");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].epoch, 1);

    // The reply carries the task the call named.
    let value = match reply.poll(world.host.kernel(), &turn) {
        hyperreactor_kernel::signals::Poll::Returned(value) => value,
        other => panic!("expected a reply, got {other:?}"),
    };
    assert_eq!(value["task"], json!("level-1"));

    // The member is consumed only after the host's receipt.
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("level-1"),
    });
    assert_eq!(stats.consumed, 1, "the clicked member is consumed");
    world.host.kernel_mut().fail(turn);
}

// ---------------------------------------------------------------------------
// R1: the shared dynamic any-click set follows the current ROI and age while
// keeping its one task ledger (consumed, quarantined and in-flight members).
// ---------------------------------------------------------------------------

fn roi_candidate(
    object_id: u64,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Candidate {
    Candidate {
        object_id,
        kind: "button".to_owned(),
        label: format!("member-{object_id}"),
        x,
        y,
        w,
        h,
        selected: false,
        generation: 1,
    }
}

/// Invoke the any tool at the host's current timeline. Unlike the historical
/// fixed-NOW helper above, this stays after the scene observations produced by
/// pumping a resize event, so only the real runtime guards decide the call.
fn click_any_now(world: &mut World, task: &str) {
    let turn = world.turn();
    let now = world.clock.now().saturating_add(1);
    let (round, reply) = world
        .host
        .signal_tool("any", &turn, json!({"task": task, "count": 1}), now)
        .expect("the tool accepts the call");
    for _ in 0..500 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = reply.poll(world.host.kernel(), &turn);
    world.host.kernel_mut().fail(turn);
}

/// Change the device's viewport and report it through the real scene-event
/// path. The same epoch keeps the task ledger across the geometry change.
fn resize_world_viewport(
    world: &mut World,
    w: u32,
    h: u32,
    dpr: f64,
    epoch: u64,
    revision: u64,
) {
    let mut info = scene("https://example.com/app", epoch, revision);
    info.viewport = hyperreactor_kernel::adapter::Viewport { w, h, dpr };
    world.device.set_scene(info);
    world
        .device
        .push(hyperreactor_kernel::adapter::DeviceMessage::Event(
            hyperreactor_kernel::adapter::Event {
                kind: hyperreactor_kernel::adapter::EventKind::Scene,
                epoch: Some(epoch),
                revision: Some(revision),
                data: json!({
                    "type": "event",
                    "kind": "scene",
                    "epoch": epoch,
                    "revision": revision,
                    "url": "https://example.com/app",
                    "title": "Recording",
                    "foreground": true,
                    "visible": true,
                    "viewport": {"w": w, "h": h, "dpr": dpr},
                }),
            },
        ));
    assert!(
        pump_until(world, |world| {
            world.host.scene().viewport.is_some_and(|v| {
                v.w == w && v.h == h && v.dpr.to_bits() == dpr.to_bits()
            })
        }),
        "the host adopted the new viewport {w}x{h}@{dpr}"
    );
}

#[test]
fn any_set_follows_a_grown_viewport_without_resetting_the_task_ledger() {
    let mut world = World::new();
    world.candidates();
    click_any_now(&mut world, "resize-task");
    let first = world.acts();
    assert_eq!(first.len(), 1, "the first member was clicked");
    assert_eq!(first[0].at.as_ref().unwrap().x, 120.0);

    // 800x600 -> 1000x600 in the same scene epoch. The formal scene-change
    // path withdraws the old listing and requests a fresh one.
    resize_world_viewport(&mut world, 1_000, 600, 1.0, 1, 2);
    assert!(
        world.host.tools().candidates().is_none(),
        "the old-ROI candidate listing was withdrawn"
    );
    click_any_now(&mut world, "resize-task");
    assert_eq!(world.acts().len(), 1, "a withdrawn listing cannot authorize a click");

    // The fresh listing contains the previously consumed member plus a new
    // member at x=900, outside the old 800x600 ROI but inside 1000x600.
    let items = vec![
        roi_candidate(1, 100, 100, 40, 20),
        roi_candidate(3, 900, 100, 40, 20),
    ];
    world.host.tools_mut().set_candidates(
        &items,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    click_any_now(&mut world, "resize-task");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the new member outside the old ROI was clicked");
    let second = acts[1].at.as_ref().expect("a coordinate click");
    assert_eq!((second.x, second.y), (920.0, 110.0));
    assert_eq!(acts[1].epoch, 1, "the same epoch kept the logical task");

    let region = world.host.scene().viewport_roi().unwrap();
    assert_eq!(region.dimensions(), (1_000, 600));
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let task = TaskKey {
        scope: 0,
        id: task_hash("resize-task"),
    };
    let stats = set.ledger_stats(task);
    assert_eq!(
        (stats.consumed, stats.quarantined, stats.held),
        (2, 0, 0),
        "both successful members share the original ledger: {stats:?}"
    );
    // The old consumed member still blocks under the same task: with both
    // visible members consumed, another call has nothing left to pick.
    click_any_now(&mut world, "resize-task");
    assert_eq!(world.acts().len(), 2, "the consumed member was not offered again");
}

#[test]
fn any_set_follows_a_dpr_growth_and_scales_the_new_member_for_the_device() {
    let mut world = World::new();
    world.candidates();
    click_any_now(&mut world, "dpr-task");
    assert_eq!(world.acts().len(), 1);

    // 800x600@1 -> 800x600@2 keeps the epoch but doubles the physical ROI.
    resize_world_viewport(&mut world, 800, 600, 2.0, 1, 2);
    assert!(world.host.tools().candidates().is_none());
    // CSS x=400 scales to physical x=800, outside the old 800-pixel-wide ROI
    // and inside the new 1600x1200 physical ROI.
    let items = vec![
        roi_candidate(1, 100, 100, 40, 20),
        roi_candidate(3, 400, 100, 40, 20),
    ];
    world.host.tools_mut().set_candidates(
        &items,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        2.0,
    );
    click_any_now(&mut world, "dpr-task");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the DPR-scaled member was clicked");
    let second = acts[1].at.as_ref().expect("a coordinate click");
    assert_eq!((second.x, second.y), (420.0, 110.0));
    let region = world.host.scene().viewport_roi().unwrap();
    assert_eq!(region.dimensions(), (1_600, 1_200));
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("dpr-task"),
    });
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (2, 0, 0));
}

#[test]
fn any_set_keeps_quarantine_and_task_conflict_after_the_viewport_grows() {
    let mut world = World::new();
    world.candidates();
    world.device.script([hyperreactor_kernel::host::testing::ActScript::uncertain(
        "the device receipt was lost",
    )]);
    click_any_now(&mut world, "resize-quarantine");
    let region = world.host.scene().viewport_roi().unwrap();
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let task = TaskKey {
        scope: 0,
        id: task_hash("resize-quarantine"),
    };
    let before = set.ledger_stats(task);
    assert_eq!(
        (before.consumed, before.quarantined, before.held),
        (0, 1, 0),
        "the uncertain member is quarantined: {before:?}"
    );

    resize_world_viewport(&mut world, 1_000, 600, 1.0, 1, 2);
    assert!(world.host.tools().candidates().is_none());
    let items = vec![
        roi_candidate(1, 100, 100, 40, 20),
        roi_candidate(3, 900, 100, 40, 20),
    ];
    world.host.tools_mut().set_candidates(
        &items,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    click_any_now(&mut world, "resize-quarantine");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the quarantined member was not retried after the resize");
    assert_eq!(acts[1].at.as_ref().unwrap().x, 920.0, "the new outer member was selected");
    let after = set.ledger_stats(task);
    assert_eq!(
        (after.consumed, after.quarantined, after.held),
        (1, 1, 0),
        "the original ledger kept quarantine and recorded the new success: {after:?}"
    );
    let quarantined = set.quarantined(task);
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].id.object, 1, "the uncertain old member remains the quarantined one");
    click_any_now(&mut world, "resize-quarantine");
    assert_eq!(world.acts().len(), 2, "quarantined and consumed members still block the task");
}

#[test]
fn any_set_follows_a_shrunk_viewport_and_refuses_members_outside_it() {
    let mut world = World::new();
    // Member 2 starts inside 800x600 but will lie outside the shrunk 500x600.
    let initial = vec![
        roi_candidate(1, 100, 100, 40, 20),
        roi_candidate(2, 700, 100, 40, 20),
    ];
    world.host.tools_mut().set_candidates(
        &initial,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    click_any_now(&mut world, "shrink-task");
    assert_eq!(world.acts().len(), 1);
    assert_eq!(world.acts()[0].at.as_ref().unwrap().x, 120.0);

    resize_world_viewport(&mut world, 500, 600, 1.0, 1, 2);
    assert!(world.host.tools().candidates().is_none());
    click_any_now(&mut world, "shrink-task");
    assert_eq!(world.acts().len(), 1, "the withdrawn old listing is unavailable");

    // A listing that still contains the old far member is unsound for the
    // shrunk viewport and must fail the entire reservation, not just skip it.
    world.host.tools_mut().set_candidates(
        &initial,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    click_any_now(&mut world, "shrink-task");
    assert_eq!(world.acts().len(), 1, "an out-of-ROI member rejects the listing");
    let region = world.host.scene().viewport_roi().unwrap();
    assert_eq!(region.dimensions(), (500, 600));
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let task = TaskKey {
        scope: 0,
        id: task_hash("shrink-task"),
    };
    assert_eq!(set.ledger_stats(task).consumed, 1, "the failed listing changed no ledger");

    // A coherent listing inside the new bounds is accepted. The old member 1
    // remains consumed and the fresh member 3 in the right edge is selected.
    let shrunk = vec![
        roi_candidate(1, 100, 100, 40, 20),
        roi_candidate(3, 440, 100, 40, 20),
    ];
    world.host.tools_mut().set_candidates(
        &shrunk,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    click_any_now(&mut world, "shrink-task");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the in-bounds new member was clicked");
    assert_eq!(acts[1].at.as_ref().unwrap().x, 460.0);
    let stats = set.ledger_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (2, 0, 0));
}

fn run_any_probe(
    set: &hyperreactor_kernel::targets::TargetSet,
    task: TaskKey,
    now: u64,
) -> (
    Option<(i32, i32)>,
    hyperreactor_kernel::tools::Status,
) {
    let mut kernel = hyperreactor_kernel::Kernel::new(2);
    let owner = kernel
        .register_trigger(
            0,
            Rights::ALL,
            hyperreactor_kernel::triggers::Trigger {
                target: hyperreactor_kernel::triggers::Target::Program(90),
                source: hyperreactor_kernel::triggers::Source::External,
                expires_us: u64::MAX,
                max_fires: 1_000.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let turn = kernel
        .trigger(
            owner,
            hyperreactor_kernel::triggers::Event::External,
            now,
            || panic!("the queued round is not fired twice"),
        )
        .unwrap();
    let stream = kernel
        .program_any_click_dynamic(turn, &set.grant(owner), task, now, |_, _| true)
        .expect("the dynamic grant accepts the turn");
    let mut at = None;
    let (_, status) = kernel
        .dispatch_next(
            || now,
            |_, job, _| {
                if let hyperreactor_kernel::tools::Action::Click { x, y } = &job.action {
                    at = Some((*x, *y));
                }
                hyperreactor_kernel::tools::Submission::Complete
            },
        )
        .unwrap()
        .expect("a queued round");
    if status == hyperreactor_kernel::tools::Status::Success {
        let _ = kernel.collect_program(stream, hyperreactor_kernel::Decision::Renew);
    }
    (at, status)
}

// Internal parameter fixture: HostConfig is baked at construction, so there
// is no formal Host hot-edit entry for tools.candidates.max_age_ms today.
// This drives the same public ToolState::any_set parameter update that the
// host's next any-click will use once a legal configuration reload exists.
#[test]
fn any_set_parameter_change_applies_the_new_max_age_to_the_next_selection() {
    let mut tools = hyperreactor_kernel::host::program::tools::ToolState::new();
    let region = Roi::new(0, 0, 800, 600).unwrap();
    let scene = Scene {
        namespace: 0,
        epoch: 1,
    };
    let items = vec![Candidate {
        object_id: 1,
        kind: "button".to_owned(),
        label: "Go".to_owned(),
        x: 100,
        y: 100,
        w: 40,
        h: 20,
        selected: false,
        generation: 1,
    }];
    // Captured at 100 us; the first any_set grants the historical 2 s age.
    tools.set_candidates(&items, scene, 100, 1.0);
    let set = tools.any_set(region, 2_000_000);
    assert!(std::sync::Arc::ptr_eq(&set, &tools.any_set(region, 2_000_000)));

    // The same parameters are a no-op; changing max_age updates the one set.
    // At now=500 the old frame is 400 us old: above the new 100 us limit, so
    // the next selection must refuse it (the stale 2 s policy would accept).
    let set = tools.any_set(region, 100);
    let stale = run_any_probe(
        &set,
        TaskKey {
            scope: 1,
            id: 1,
        },
        500,
    );
    assert_eq!(
        (stale.0, stale.1),
        (None, hyperreactor_kernel::tools::Status::ConditionFailed),
        "the old frame exceeds the newly configured max_age"
    );

    // A fresh frame within the new limit passes through the same set/ledger
    // and is selected at its actual coordinate.
    tools.set_candidates(&items, scene, 450, 1.0);
    let fresh = run_any_probe(
        &tools.any_set(region, 100),
        TaskKey {
            scope: 1,
            id: 2,
        },
        500,
    );
    assert_eq!(
        fresh.0,
        Some((120, 110)),
        "the fresh frame passes under the new max_age"
    );
    assert_eq!(fresh.1, hyperreactor_kernel::tools::Status::Success);
}

#[test]
fn a_second_signal_with_the_same_task_key_takes_another_member() {
    let mut world = World::new();
    world.candidates();
    for _ in 0..2 {
        let turn = world.turn();
        world
            .host
            .signal_tool("any", &turn, json!({"task": "level-1", "count": 1}), NOW + 1)
            .expect("the tool accepts the call");
        for _ in 0..200 {
            if world.host.rounds().is_empty() {
                break;
            }
            world.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        world.host.kernel_mut().fail(turn);
    }
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "two clicks, never the same member twice");
    assert_ne!(
        acts[0].at, acts[1].at,
        "the consumed member is not served again"
    );
}

#[test]
fn an_invalid_payload_fails_the_round_with_a_reason() {
    let mut world = World::new();
    world.candidates();
    let turn = world.turn();
    let (round, _reply) = world
        .host
        .signal_tool("any", &turn, json!({"count": 1}), NOW + 1)
        .expect("the call reaches the tool Trigger");
    for _ in 0..200 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.acts().is_empty(), "nothing was clicked");
    let aborted = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect::<Vec<_>>();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("`task` is missing or is not a string")),
        "the failure names the missing field: {aborted:?}"
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn a_caller_without_view_or_hid_is_refused() {
    let mut world = World::new();
    world.candidates();
    let turn = world.turn();
    // Take the capability bits the tool needs away from the caller. The host
    // entry only checks `signal`; the tool program itself checks `view` and
    // `hid` against the kernel-authenticated sender of the call.
    assert!(world.host.kernel_mut().revoke(
        None,
        world.caller,
        Rights::VIEW | Rights::HID,
        |_, _, _| true
    ));
    let call = world
        .host
        .signal_tool("any", &turn, json!({"task": "level-1", "count": 1}), NOW + 1);
    assert!(call.is_some(), "the call reaches the tool Trigger");
    let (round, _reply) = call.unwrap();
    for _ in 0..200 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.acts().is_empty(), "no click without the caller's hid");
    let aborted: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("the caller lacks view or hid")),
        "the tool program refused the caller: {aborted:?}"
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn an_identity_named_in_the_payload_is_ignored() {
    let mut world = World::new();
    world.candidates();
    // The caller has no hid, and the payload claims to be somebody else. The
    // tool program authorizes the kernel-authenticated sender of the call,
    // never a field of the payload.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, world.caller, Rights::HID, |_, _, _| true));
    let turn = world.turn();
    let forged = json!({
        "task": "forged-1",
        "count": 1,
        "caller": {"kernel": 1, "slot": 0, "generation": 1},
        "from": world.caller.slot(),
        "sender": world.caller.slot(),
        "identity": "root",
    });
    let (round, _reply) = world
        .host
        .signal_tool("any", &turn, forged, NOW + 1)
        .expect("the call reaches the tool Trigger");
    for _ in 0..200 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.acts().is_empty(), "a forged identity buys nothing");
    let aborted: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("the caller lacks view or hid")),
        "the authenticated sender decided: {aborted:?}"
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn a_tool_round_without_an_authenticated_sender_is_refused() {
    // A plain named signal starts no tool round at all: the host refuses it
    // before the round can occupy the tool's queue.
    let mut world = World::new();
    world.candidates();
    let handle = world.host.tool_handle("any").expect("the any Trigger");
    let now = world.clock.now();
    let model = world.host.model_configured();
    let turns = world.host.kernel_mut().deliver(
        Event::Signal {
            name: "any".to_owned(),
        },
        now,
        |_handle| model,
    );
    assert!(!turns.is_empty(), "the signal reaches the tool Trigger");
    for turn in turns {
        assert!(
            turn.sender().is_none(),
            "a signal-delivered round carries no authenticated sender"
        );
        world.host.dispatch(turn, world.clock.now());
    }
    for _ in 0..200 {
        if world.host.rounds().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.acts().is_empty());
    let aborted: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("a tool is reachable only through a call")),
        "{aborted:?}"
    );
    let _ = handle;
}

#[test]
fn an_unrelated_named_signal_never_starts_a_tool_round() {
    let mut world = World::new();
    world.candidates();
    let now = world.clock.now();
    let model = world.host.model_configured();
    let turns = world.host.kernel_mut().deliver(
        Event::Signal {
            name: "totally-unrelated".to_owned(),
        },
        now,
        |_handle| model,
    );
    // The wildcard name reaches the tool Trigger, but a signal has no
    // authenticated sender, so the round is refused before it starts.
    for turn in turns {
        world.host.dispatch(turn, world.clock.now());
    }
    for _ in 0..50 {
        world.step();
    }
    assert!(world.acts().is_empty(), "no click comes from a signal");
    assert!(
        world
            .host
            .bus()
            .snapshot(0)
            .iter()
            .all(|event| event.kind != EventKind::ProgramEnqueued),
        "no tool round entered the program queue"
    );
}

#[test]
fn a_caller_that_is_not_a_model_round_is_refused() {
    use hyperreactor_kernel::contract::config::{ExternalSpec, ProgramRef, SourceKind, TargetKind};
    use hyperreactor_kernel::entries::Access;
    use hyperreactor_kernel::host::program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec};
    use hyperreactor_kernel::programs::{Limits, Policy};

    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    // The caller is a program: it holds every capability, but it is not a
    // model round.
    let target_cell = Arc::new(Mutex::new(None));
    let caller_target = target_cell.clone();
    let caller = Arc::new(move |ctx: &mut ProgramCtx| {
        let target = caller_target
            .lock()
            .unwrap()
            .expect("the tool handle is bound before the round starts");
        let _ = ctx.call(target, json!({"task": "program-1", "count": 1}));
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(30, Limits {
        concurrency: 2.try_into().unwrap(),
        pending_per_trigger: 4.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    })
    .entry(EntrySpec {
        name: "ask".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(caller),
    }));
    let mut config = hyperreactor_kernel::host::config::HostConfig::default();
    config.concurrency.slots = 8;
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    for _ in 0..500 {
        if host.scene().observed {
            break;
        }
        host.step(NOW);
        std::thread::sleep(Duration::from_millis(1));
    }
    let tool = host.tool_handle("any").expect("the any Trigger");
    *target_cell.lock().unwrap() = Some(tool);
    let items = vec![Candidate {
        object_id: 1,
        kind: "button".to_owned(),
        label: "Go".to_owned(),
        x: 100,
        y: 100,
        w: 40,
        h: 20,
        selected: false,
        generation: 1,
    }];
    host.tools_mut().set_candidates(
        &items,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        NOW,
        1.0,
    );
    let mut caller_config = hyperreactor_kernel::contract::TriggerConfig::default();
    caller_config.source.kind = SourceKind::External;
    caller_config.source.external = Some(ExternalSpec {
        channel: "ask".to_owned(),
    });
    caller_config.target.kind = TargetKind::Program;
    caller_config.target.program = Some(ProgramRef {
        id: 30,
        version: None,
        function: "ask".to_owned(),
    });
    caller_config.lifecycle.renew_mode =
        hyperreactor_kernel::contract::config::RenewMode::Auto;
    caller_config.limits.budget.rpm_class =
        hyperreactor_kernel::contract::config::RpmClass::Shared;
    caller_config.limits.expires_at_us = Some(u64::MAX / 2);
    let caller_handle = host
        .register(
            3,
            hyperreactor_kernel::Ring::Reactor,
            Rights::ALL,
            Arc::new(caller_config),
            NOW,
        )
        .expect("the program caller");
    // The caller needs a grant for the tool entry it calls.
    let tool_target = host.kernel().target(tool).expect("the tool target");
    assert!(host
        .kernel_mut()
        .set_call_grant(caller_handle, tool_target, true));
    host.deliver(
        Event::ExternalChannel {
            channel: "ask".to_owned(),
        },
        NOW + 1,
    );
    for _ in 0..300 {
        let now = clock.advance(100);
        host.step(now);
        if host
            .bus()
            .snapshot(0)
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(device.acts().is_empty(), "only a model round may click");
    let aborted: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("the caller is not a model round")),
        "{aborted:?}"
    );
}

#[test]
fn the_track_tool_checks_the_callers_hid_too() {
    let mut world = World::new();
    let turn = world.turn();
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, world.caller, Rights::HID, |_, _, _| true));
    let call = world
        .host
        .signal_tool("track", &turn, json!({"track": "t1"}), NOW + 1);
    assert!(call.is_some(), "the call reaches the tool Trigger");
    let (round, _reply) = call.unwrap();
    for _ in 0..200 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.acts().is_empty());
    let aborted: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted
            .iter()
            .any(|event| event.data["reason"] == json!("the caller lacks view or hid")),
        "the track tool refused a caller without hid: {aborted:?}"
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn a_selector_filters_one_call_and_leaves_the_shared_set_alone() {
    let mut world = World::new();
    world.candidates();
    // A call that only wants the "Go" button.
    let turn = world.turn();
    world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task": "selector-1", "count": 1, "selector": {"label": "Go"}}),
            NOW + 1,
        )
        .expect("the tool accepts the call");
    for _ in 0..200 {
        if world.host.rounds().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    world.host.kernel_mut().fail(turn);
    assert_eq!(world.acts().len(), 1);
    // The shared observation still holds both members: a selector filters its
    // own call and never rewrites it.
    let shared = world
        .host
        .tools()
        .candidates()
        .expect("the shared candidate observation");
    assert_eq!(shared.members.len(), 2, "the shared set was not narrowed");

    // A later call without a selector still sees the whole shared set.
    let turn = world.turn();
    world
        .host
        .signal_tool("any", &turn, json!({"task": "selector-2", "count": 1}), NOW + 2)
        .expect("the tool accepts the call");
    for _ in 0..200 {
        if world.host.rounds().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    world.host.kernel_mut().fail(turn);
    assert_eq!(world.acts().len(), 2);
}

#[test]
fn the_track_tool_fails_when_the_target_is_gone() {
    let mut world = World::new();
    let track_handle = world.host.tool_handle("track").expect("the track Trigger");
    // A view pool the host publishes into, and an icon inside it.
    let bounds = Roi::new(0, 0, 64, 48).unwrap();
    let pool = world.host.tools_mut().view(bounds).expect("a view pool");
    let icon_pixels = |with_icon: bool| {
        let mut pixels = vec![0u8; 64 * 48 * 4];
        if with_icon {
            for y in 8..16 {
                for x in 8..16 {
                    let at = (y * 64 + x) * 4;
                    pixels[at] = 255;
                    pixels[at + 1] = 0;
                    pixels[at + 2] = 0;
                    pixels[at + 3] = 255;
                }
            }
        }
        pixels
    };
    {
        let mut guard = pool.lock().unwrap();
        let pixels = icon_pixels(true);
        guard
            .try_publish(NOW, |dst| {
                dst.copy_from_slice(&pixels);
                Ok(())
            })
            .expect("the frame is published");
    }
    let frame = pool.lock().unwrap().latest().expect("the published frame");
    let icon = Arc::new(Icon::bgra(8, 8, {
        let mut pixels = vec![0u8; 8 * 8 * 4];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[255, 0, 0, 255]);
        }
        pixels
    }, 8).expect("the icon"));
    let region = bounds;
    let mut tracker = Tracker::start(
        track_handle,
        icon,
        region,
        &frame,
        (12, 12),
        TrackPolicy {
            speed_px_s: 1_000,
            max_gap_us: 1_000_000,
            max_age_us: 1_000_000,
            max_error_px: 2,
        },
        Method::LastPosition,
        None,
    )
    .expect("the tracker starts on the icon");
    world.host.tools_mut().bind_track("t1", tracker.reference());

    // The target is there: the click goes to the device.
    let turn = world.turn();
    let (round, _reply) = world
        .host
        .signal_tool("track", &turn, json!({"track": "t1"}), NOW + 1)
        .expect("the tool accepts the call");
    for _ in 0..200 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(world.acts().len(), 1, "the tracked target was clicked");
    world.host.kernel_mut().fail(turn);

    // The target disappears: the reference is lost and the tool fails.
    {
        let mut guard = pool.lock().unwrap();
        let pixels = icon_pixels(false);
        guard
            .try_publish(NOW + 2_000, |dst| {
                dst.copy_from_slice(&pixels);
                Ok(())
            })
            .expect("the second frame is published");
    }
    let gone = pool.lock().unwrap().latest().unwrap();
    tracker.observe(&gone);
    assert_ne!(
        tracker.state(),
        hyperreactor_kernel::tracking::State::Visible,
        "the reference no longer names a visible target"
    );

    let turn = world.turn();
    let refused = world
        .host
        .signal_tool("track", &turn, json!({"track": "t1"}), NOW + 3_000);
    assert!(refused.is_some(), "the call reaches the tool Trigger");
    for _ in 0..200 {
        if world.host.rounds().is_empty() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(world.acts().len(), 1, "no click was sent for a lost target");
    world.host.kernel_mut().fail(turn);
}

fn click_any_once(world: &mut World, task: &str) {
    let turn = world.turn();
    let (round, reply) = world
        .host
        .signal_tool("any", &turn, json!({"task": task, "count": 1}), NOW + 1)
        .expect("the tool accepts the call");
    for _ in 0..500 {
        if world.host.rounds().get(round).is_none() {
            break;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = reply.poll(world.host.kernel(), &turn);
    world.host.kernel_mut().fail(turn);
}

#[test]
fn a_definite_failure_releases_and_an_unknown_receipt_quarantines_without_retry() {
    // A definite device rejection releases the reserved member: the next call
    // for the same task may choose it again, and it is not consumed.
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::rejected(
            "the target refused the click",
        )]);
    click_any_once(&mut world, "task-fail");
    click_any_once(&mut world, "task-fail");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "one act per call");
    assert_eq!(acts[0].at, acts[1].at, "a clear failure releases the same member");
    assert_eq!(world.acts().len(), 2, "the failed act was not replayed automatically");

    // An uncertain receipt quarantines the member: the same task chooses the
    // other member next time, never retrying the unknown effect automatically.
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::uncertain(
            "the receipt was lost",
        )]);
    click_any_once(&mut world, "task-unknown");
    click_any_once(&mut world, "task-unknown");
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the uncertain member is not retried");
    assert_ne!(acts[0].at, acts[1].at, "the quarantined member is skipped");
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let quarantined = set.quarantined(TaskKey {
        scope: 0,
        id: task_hash("task-unknown"),
    });
    assert_eq!(quarantined.len(), 1, "the unknown member stays quarantined: {quarantined:?}");
}

// ---------------------------------------------------------------------------
// T2/T3 migrated audit probes and positive/negative controls
// ---------------------------------------------------------------------------

fn selector_send(world: &mut World, args: serde_json::Value) {
    let turn = world.turn();
    let call = world.host.signal_tool("any", &turn, args, world.clock.now() + 1);
    assert!(call.is_some(), "the call reaches the tool Trigger");
    let settled = pump_until(world, |world| world.host.rounds().is_empty());
    assert!(settled && world.host.rounds().is_empty(), "the tool round settles");
    world.host.kernel_mut().fail(turn);
}

fn pump_until(world: &mut World, mut done: impl FnMut(&World) -> bool) -> bool {
    for _ in 0..800 {
        if done(world) {
            return true;
        }
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    done(world)
}

fn selector_aborts(world: &World) -> Vec<String> {
    world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
        .collect()
}

fn register_external_model(host: &mut Host, slot: usize, channel: &str, now: u64) -> Handle {
    let mut caller = TriggerConfig::default();
    caller.source.kind = SourceKind::External;
    caller.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    caller.target.kind = TargetKind::Llm;
    caller.limits.budget.rpm_class = RpmClass::Shared;
    caller.limits.expires_at_us = Some(u64::MAX / 2);
    host.register(slot, Ring::Reactor, Rights::ALL, Arc::new(caller), now)
        .expect("the external model caller registers")
}

fn turn_for(world: &mut World, caller: Handle, channel: &str) -> hyperreactor_kernel::Turn {
    world
        .host
        .kernel_mut()
        .trigger(
            caller,
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            world.clock.now(),
            || true,
        )
        .expect("the caller turn starts")
}

#[test]
fn audit_only_explicit_id_two() {
    let mut world = World::new();
    world.candidates();
    audit_send_selector(&mut world, json!({"task":"one","count":1,"selector":{"ids":[2]}}));
    let acts = world.acts();
    assert_eq!(acts.len(), 1);
    let point = acts[0].at.as_ref().unwrap();
    assert!(
        (300.0..340.0).contains(&point.x) && (200.0..220.0).contains(&point.y),
        "ID 2 required, actual {point:?}"
    );
}

fn audit_send_selector(world: &mut World, args: serde_json::Value) {
    selector_send(world, args);
}

#[test]
fn audit_missing_id_must_not_click() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"one","count":1,"selector":{"ids":[999]}}));
    assert!(world.acts().is_empty(), "unknown id produced {:?}", world.acts());
    // The stream never finds a member, so no reservation is created and the
    // kernel reports ConditionFailed. The host must not count that as a
    // consumed member; its missing reservation is visible as an unsettled
    // receipt, not silently swallowed.
    let events = world.host.bus().snapshot(0);
    let unsettled: Vec<_> = events
        .iter()
        .filter(|event| event.kind == EventKind::Other("tool.receipt_unsettled".to_owned()))
        .collect();
    assert_eq!(unsettled.len(), 1, "no reservation is reported: {events:?}");
    assert_eq!(unsettled[0].data["status"], json!("ConditionFailed"));
    assert_eq!(unsettled[0].data["disposition"], json!("Unknown"));
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("one"),
    });
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
}

#[test]
#[allow(deprecated)]
fn audit_derived_receipt_consumes() {
    let mut world = World::new();
    world.candidates();
    let selector = json!({"label":"Go"});
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world
        .host
        .tools_mut()
        .any_set_for(Some(&selector), region, 2_000_000);
    selector_send(
        &mut world,
        json!({"task":"one","count":1,"selector":selector}),
    );
    assert_eq!(world.acts().len(), 1);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("one"),
    });
    assert_eq!(stats.consumed, 1, "after success: {stats:?}");
    assert_eq!(stats.held, 0, "the reservation is settled, not left held: {stats:?}");
}

#[test]
#[allow(deprecated)]
fn audit_old_selector_not_reused_after_refresh() {
    let mut world = World::new();
    world.candidates();
    let selector = json!({"label":"Go"});
    let region = world.host.scene().viewport_roi().unwrap();
    let _set = world
        .host
        .tools_mut()
        .any_set_for(Some(&selector), region, 2_000_000);
    let changed = Candidate {
        object_id: 1,
        kind: "button".into(),
        label: "Stop".into(),
        x: 100,
        y: 100,
        w: 40,
        h: 20,
        selected: false,
        generation: 1,
    };
    world.host.tools_mut().set_candidates(
        &[changed],
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    selector_send(&mut world, json!({"task":"two","count":1,"selector":selector}));
    assert!(
        world.acts().is_empty(),
        "stale label produced {:?}",
        world.acts()
    );
}

#[test]
fn audit_overlap_same_task_one_consumption() {
    let mut world = World::new();
    world.candidates();
    selector_send(
        &mut world,
        json!({"task":"one","count":1,"selector":{"label":"Go"}}),
    );
    selector_send(
        &mut world,
        json!({"task":"one","count":1,"selector":{"kind":"button","label":"Go"}}),
    );
    assert_eq!(
        world.acts().len(),
        1,
        "same object, same logical task, two selectors: {:?}",
        world.acts()
    );
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("one"),
    });
    assert_eq!(stats.consumed, 1, "{stats:?}");
    assert_eq!(stats.held, 0, "{stats:?}");
}

#[test]
fn selector_is_a_strict_intersection_and_unknown_fields_are_refused() {
    let mut world = World::new();
    world.candidates();
    let region = world.host.scene().viewport_roi().unwrap();

    // ids + kind + label all have to hold for the same metadata version.
    selector_send(
        &mut world,
        json!({"task":"intersection","count":1,"selector":{"ids":[2],"kind":"button","label":"Sto"}}),
    );
    let acts = world.acts();
    assert_eq!(acts.len(), 1, "the intersection selected exactly Stop");
    assert_eq!(acts[0].at.as_ref().unwrap().x, 320.0);

    // A partial allowlist never expands to everything: only the known id 2
    // remains eligible and id 1 is never clicked.
    selector_send(
        &mut world,
        json!({"task":"partial","count":1,"selector":{"ids":[2,999]}}),
    );
    assert_eq!(world.acts().len(), 2);
    assert_eq!(world.acts()[1].at.as_ref().unwrap().x, 320.0);

    // An empty intersection is refused with no effect.
    selector_send(
        &mut world,
        json!({"task":"empty-intersection","count":1,"selector":{"ids":[1],"kind":"button","label":"Stop"}}),
    );
    assert_eq!(world.acts().len(), 2, "an empty intersection clicks nothing");

    let invalid = [
        json!("Go"),
        json!(2),
        json!(null),
        json!({}),
        json!({"ids":"2"}),
        json!({"ids":[]}),
        json!({"ids":[0]}),
        json!({"ids":[2,2]}),
        json!({"ids":[2.5]}),
        json!({"kind":""}),
        json!({"kind":3}),
        json!({"label":""}),
        json!({"label":false}),
        json!({"label":"Stop","unknown":true}),
        json!({"ids":[2],"extra":1}),
    ];
    for selector in invalid {
        let before = selector_aborts(&world).len();
        selector_send(
            &mut world,
            json!({"task":"invalid","count":1,"selector":selector}),
        );
        let aborts = selector_aborts(&world);
        assert_eq!(aborts.len(), before + 1, "invalid selector {selector} aborted");
        assert!(
            aborts.last().unwrap().starts_with("invalid selector:"),
            "invalid selector {selector} reported its reason: {:?}",
            aborts.last()
        );
        assert_eq!(world.acts().len(), 2, "invalid selector {selector} clicked nothing");
    }

    // Positive control after the refusals: a valid call still works and the
    // shared ledger reports the successful reservation.
    selector_send(
        &mut world,
        json!({"task":"valid","count":1,"selector":{"ids":[1]}}),
    );
    assert_eq!(world.acts().len(), 3);
    assert_eq!(world.acts()[2].at.as_ref().unwrap().x, 120.0);
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("valid"),
    });
    assert_eq!((stats.consumed, stats.held), (1, 0), "{stats:?}");
}

#[test]
fn selector_ids_follow_identity_not_array_position_or_label() {
    let mut world = World::new();
    // The list order changed and the labels changed too; object 2 is still
    // Stop at (300,200) and object 1 is still Go. Only the metadata of the
    // current version is consulted.
    let items = vec![
        Candidate {
            object_id: 2,
            kind: "button".to_owned(),
            label: "Stop".to_owned(),
            x: 300,
            y: 200,
            w: 40,
            h: 20,
            selected: false,
            generation: 1,
        },
        Candidate {
            object_id: 1,
            kind: "button".to_owned(),
            label: "Go".to_owned(),
            x: 100,
            y: 100,
            w: 40,
            h: 20,
            selected: false,
            generation: 1,
        },
    ];
    world.host.tools_mut().set_candidates(
        &items,
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    selector_send(
        &mut world,
        json!({"task":"reordered","count":1,"selector":{"ids":[2]}}),
    );
    assert_eq!(world.acts().len(), 1);
    assert_eq!(world.acts()[0].at.as_ref().unwrap().x, 320.0);
    selector_send(
        &mut world,
        json!({"task":"reordered-2","count":1,"selector":{"ids":[1],"label":"Go"}}),
    );
    assert_eq!(world.acts().len(), 2);
    assert_eq!(world.acts()[1].at.as_ref().unwrap().x, 120.0);
}

#[test]
fn any_count_must_be_one_before_any_selection() {
    let mut world = World::new();
    world.candidates();
    let counts = [
        None,
        Some(json!(2)),
        Some(json!(0)),
        Some(json!(3)),
        Some(json!("1")),
        Some(serde_json::Value::Null),
    ];
    for count in counts {
        let mut payload = json!({
            "task": "count-check",
            "selector": {"ids": [1, 2]},
            "scope": 0,
        });
        if let Some(count) = count.clone() {
            payload["count"] = count;
        }
        let before = selector_aborts(&world).len();
        selector_send(&mut world, payload);
        let aborts = selector_aborts(&world);
        assert_eq!(aborts.len(), before + 1, "count {count:?} refused");
        assert!(
            aborts.last().unwrap().contains("count` must be 1"),
            "count {count:?} reason: {:?}",
            aborts.last()
        );
        assert!(world.acts().is_empty(), "count {count:?} clicked nothing");
    }
    // Positive control for the only promised count.
    selector_send(
        &mut world,
        json!({"task":"count-check","count":1,"selector":{"ids":[1,2]}}),
    );
    assert_eq!(world.acts().len(), 1, "count=1 clicks exactly one member");
    assert_eq!(world.acts()[0].at.as_ref().unwrap().x, 120.0);
}

#[test]
fn different_tasks_may_click_the_same_member_and_each_consumes_once() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"task-a","count":1}));
    selector_send(&mut world, json!({"task":"task-b","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "different logical tasks act independently");
    assert_eq!(acts[0].at, acts[1].at, "both tasks may operate the same member");
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    for task in ["task-a", "task-b"] {
        let stats = set.ledger_stats(TaskKey {
            scope: 0,
            id: task_hash(task),
        });
        assert_eq!((stats.consumed, stats.held), (1, 0), "{task}: {stats:?}");
    }
    // The first task's member is consumed, so its next call takes the other
    // member; the second task's consumption is untouched.
    selector_send(&mut world, json!({"task":"task-a","count":1}));
    assert_eq!(world.acts().len(), 3);
    assert_eq!(world.acts()[2].at.as_ref().unwrap().x, 320.0);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("task-a"),
    });
    assert_eq!((stats.consumed, stats.held), (2, 0), "{stats:?}");
}

#[test]
fn explicit_task_shared_across_triggers_never_clicks_the_same_member_twice() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let now = world.clock.now();
    let second = register_external_model(&mut world.host, 1, "caller-2", now);
    let first_turn = {
        let caller = world.caller;
        turn_for(&mut world, caller, "caller")
    };
    let second_turn = turn_for(&mut world, second, "caller-2");
    let first = world.host.signal_tool(
        "any",
        &first_turn,
        json!({"task":"shared-level","scope":0,"count":1,"selector":{"label":"Go"}}),
        now + 1,
    );
    assert!(first.is_some());
    assert!(
        pump_until(&mut world, |world| !world.device.held_tickets().is_empty()),
        "the first trigger's reserve reached the device"
    );
    let second_call = world.host.signal_tool(
        "any",
        &second_turn,
        json!({"task":"shared-level","scope":0,"count":1,"selector":{"kind":"button","label":"Go"}}),
        world.clock.now() + 1,
    );
    assert!(second_call.is_some());
    pump_until(&mut world, |world| world.host.rounds().is_empty());
    assert_eq!(
        world.acts().len(),
        1,
        "the second trigger used a different selector but the same member is already held: {:?}",
        world.acts()
    );
    assert_eq!(world.device.held_tickets().len(), 1);

    world.device.start_acts();
    assert!(
        pump_until(&mut world, |world| world.host.rounds().is_empty()),
        "the shared round settles after the receipt"
    );
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("shared-level"),
    });
    assert_eq!((stats.consumed, stats.held), (1, 0), "{stats:?}");
    world.host.kernel_mut().fail(first_turn);
    world.host.kernel_mut().fail(second_turn);
}

#[test]
fn queued_second_trigger_for_the_same_task_takes_the_next_member() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let now = world.clock.now();
    let second = register_external_model(&mut world.host, 1, "caller-2", now);

    let first_turn = {
        let caller = world.caller;
        turn_for(&mut world, caller, "caller")
    };
    let first = world.host.signal_tool(
        "any",
        &first_turn,
        json!({"task":"shared-level","count":1,"selector":{"ids":[1]}}),
        now + 1,
    );
    assert!(first.is_some());
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1));

    // Same task and a wider selector issued concurrently by a second Trigger.
    // The tool lane admits it (Parallel, two in flight); the kernel's widget
    // resources keep its click queued behind the first one. Nothing has been
    // consumed yet, so its ledger decision is made only after the first
    // receipt when it is finally handed the pointer.
    let second_turn = turn_for(&mut world, second, "caller-2");
    let second_call = world.host.signal_tool(
        "any",
        &second_turn,
        json!({"task":"shared-level","count":1,"selector":{"kind":"button"}}),
        world.clock.now() + 1,
    );
    assert!(second_call.is_some());
    assert!(
        pump_until(&mut world, |world| world.host.rounds().len() >= 2),
        "both tool rounds are admitted while the first click is held"
    );
    assert_eq!(
        world.acts().len(),
        1,
        "physical HID resources serialize dispatch; the second click is queued: {:?}",
        world.acts()
    );

    world.device.start_acts();
    assert!(
        pump_until(&mut world, |world| {
            world.acts().len() == 2 && world.device.held_tickets().len() == 1
        }),
        "the queued invocation reaches the device after the first receipt"
    );
    let acts = world.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[0].at.as_ref().unwrap().x, 120.0, "Go was taken first");
    assert_eq!(
        acts[1].at.as_ref().unwrap().x,
        320.0,
        "after Go was consumed the same task selected Stop, not a duplicate Go"
    );
    world.device.start_acts();
    assert!(
        pump_until(&mut world, |world| world.host.rounds().is_empty()),
        "both queued invocations settle after their receipts"
    );
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("shared-level"),
    });
    assert_eq!((stats.consumed, stats.held), (2, 0), "{stats:?}");
    world.host.kernel_mut().fail(first_turn);
    world.host.kernel_mut().fail(second_turn);
}

#[test]
fn another_task_is_not_blocked_by_the_first_tasks_consumption_of_a_member() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let now = world.clock.now();
    let second = register_external_model(&mut world.host, 1, "caller-2", now);
    let first_turn = {
        let caller = world.caller;
        turn_for(&mut world, caller, "caller")
    };
    let first = world.host.signal_tool(
        "any",
        &first_turn,
        json!({"task":"task-a","count":1,"selector":{"ids":[1]}}),
        now + 1,
    );
    assert!(first.is_some());
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1));

    let second_turn = turn_for(&mut world, second, "caller-2");
    let second_call = world.host.signal_tool(
        "any",
        &second_turn,
        json!({"task":"task-b","count":1,"selector":{"ids":[1]}}),
        world.clock.now() + 1,
    );
    assert!(second_call.is_some());
    // Answer the first click. The second task's queued call still targets Go,
    // because the first task's consumption belongs only to its own ledger.
    world.device.start_acts();
    assert!(pump_until(&mut world, |world| {
        world.acts().len() == 2 && world.device.held_tickets().len() == 1
    }));
    let acts = world.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[0].at, acts[1].at, "the other task operated the same member");
    world.device.start_acts();
    assert!(pump_until(&mut world, |world| world.host.rounds().is_empty()));
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    for task in ["task-a", "task-b"] {
        let stats = set.ledger_stats(TaskKey {
            scope: 0,
            id: task_hash(task),
        });
        assert_eq!((stats.consumed, stats.held), (1, 0), "{task}: {stats:?}");
    }
    world.host.kernel_mut().fail(first_turn);
    world.host.kernel_mut().fail(second_turn);
}

#[test]
fn a_receipt_after_the_lease_timed_out_is_quarantined_not_consumed() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let now = world.clock.now();
    let turn = {
        let caller = world.caller;
        turn_for(&mut world, caller, "caller")
    };
    let call = world.host.signal_tool(
        "any",
        &turn,
        json!({"task":"late-receipt","count":1,"selector":{"ids":[1]}}),
        now + 1,
    );
    assert!(call.is_some());
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1));
    let ticket = world.device.held_tickets()[0];
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let late = world.clock.advance(3_000_000);
    let swept = set.sweep(late);
    assert_eq!(swept.quarantined, 1, "a started lease is quarantined at timeout: {swept:?}");
    let task = TaskKey {
        scope: 0,
        id: task_hash("late-receipt"),
    };
    let timed_out = set.ledger_stats(task);
    assert_eq!((timed_out.consumed, timed_out.quarantined, timed_out.held), (0, 1, 0), "{timed_out:?}");
    assert_eq!(set.quarantined(task).len(), 1);

    // The device did apply it, but its receipt arrives after the ledger timed
    // out. It must not revive the reservation or consume the member.
    assert!(world.device.answer_held(ticket, hyperreactor_kernel::host::testing::ActScript::applied()));
    assert!(pump_until(&mut world, |world| world.host.rounds().is_empty()));
    let after = set.ledger_stats(task);
    assert_eq!((after.consumed, after.quarantined, after.held), (0, 1, 0), "{after:?}");
    let unsettled: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("tool.receipt_unsettled".to_owned()))
        .collect();
    assert_eq!(unsettled.len(), 1, "the late receipt is reported: {unsettled:?}");
    assert_eq!(unsettled[0].data["disposition"], json!("Unknown"));
    assert!(world.acts().len() == 1, "the action was sent once and never replayed");

    world.host.kernel_mut().fail(turn);
    // Another invocation for the same task skips the quarantined member and
    // takes the next eligible one instead of retrying the unknown effect.
    // The candidate observation itself is older than the 2 s input age after
    // the simulated lease timeout; refresh it before the next invocation.
    world.candidates();
    world.device.hold_acts(false);
    selector_send(&mut world, json!({"task":"late-receipt","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "only the fresh, non-quarantined member was clicked; aborts={:?} events={:?}", selector_aborts(&world), world.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data.clone())).collect::<Vec<_>>());
    assert_eq!(acts[1].at.as_ref().unwrap().x, 320.0);
}

#[test]
fn a_duplicate_host_receipt_is_not_applied_twice() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let now = world.clock.now();
    let turn = {
        let caller = world.caller;
        turn_for(&mut world, caller, "caller")
    };
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"one-receipt","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the call reaches the tool Trigger");
    assert!(pump_until(&mut world, |world| world.device.held_tickets().len() == 1));
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the tool round has its kernel stream");
    world.device.start_acts();
    assert!(pump_until(&mut world, |world| world.host.rounds().is_empty()));
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let task = TaskKey {
        scope: 0,
        id: task_hash("one-receipt"),
    };
    let settled = set.ledger_stats(task);
    assert_eq!((settled.consumed, settled.quarantined, settled.held), (1, 0, 0), "{settled:?}");

    // The host already consumed its single pending receipt for this stream.
    // Replaying the same terminal status must be reported as having no pending
    // receipt, not as another success.
    let duplicate = world.host.tools_mut().settle_any(
        stream,
        hyperreactor_kernel::tools::Status::Success,
        false,
        world.clock.now(),
    );
    assert_eq!(duplicate, None, "a stream settles at most once");
    let again = set.ledger_stats(task);
    assert_eq!(
        (again.consumed, again.quarantined, again.held),
        (1, 0, 0),
        "duplicate receipt changed nothing: {again:?}"
    );
    assert_eq!(world.acts().len(), 1, "no replay of the effect");
    world.host.kernel_mut().fail(turn);
}

#[test]
fn the_same_object_in_a_new_generation_can_be_clicked_again_by_the_same_task() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"state-change","count":1,"selector":{"ids":[1]}}));
    assert_eq!(world.acts().len(), 1);
    let first = world.acts()[0].clone();

    // The object number is reused at the same place, but the trusted identity
    // now carries generation 2: this is a new member/state, not a retry of the
    // consumed generation 1. The same logical task may operate it again.
    let changed = Candidate {
        object_id: 1,
        kind: "button".to_owned(),
        label: "Go".to_owned(),
        x: 100,
        y: 100,
        w: 40,
        h: 20,
        selected: false,
        generation: 2,
    };
    world.host.tools_mut().set_candidates(
        &[changed],
        Scene {
            namespace: 0,
            epoch: 1,
        },
        world.clock.now(),
        1.0,
    );
    selector_send(&mut world, json!({"task":"state-change","count":1,"selector":{"ids":[1]}}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the new generation is eligible at the same point: {acts:?}");
    assert_eq!(acts[1].at, first.at, "the same physical point was clicked for the new state");
    let region = world.host.scene().viewport_roi().unwrap();
    let set = world.host.tools_mut().any_set(region, 2_000_000);
    let stats = set.ledger_stats(TaskKey {
        scope: 0,
        id: task_hash("state-change"),
    });
    assert_eq!((stats.consumed, stats.held), (2, 0), "both identities are consumed once: {stats:?}");

    // Repeating generation 2 without another generation bump is still blocked.
    selector_send(&mut world, json!({"task":"state-change","count":1,"selector":{"ids":[1]}}));
    assert_eq!(world.acts().len(), 2, "the same generation is never clicked twice for the task");
}

#[test]
fn a_successful_track_tool_never_emits_unsettled_any_receipt() {
    // Regression for review B1: the track tool returns HostResult::Stream but
    // did not register a pending any-click receipt. Its successful click must
    // not be reported as an unsettled any receipt.
    let mut world = World::new();
    let track_handle = world.host.tool_handle("track").expect("the track Trigger");
    let bounds = Roi::new(0, 0, 64, 48).unwrap();
    let pool = world.host.tools_mut().view(bounds).expect("a view pool");
    let mut pixels = vec![0u8; 64 * 48 * 4];
    for y in 8..16 {
        for x in 8..16 {
            let at = (y * 64 + x) * 4;
            pixels[at] = 255;
            pixels[at + 1] = 0;
            pixels[at + 2] = 0;
            pixels[at + 3] = 255;
        }
    }
    {
        let mut guard = pool.lock().unwrap();
        guard
            .try_publish(NOW, |dst| {
                dst.copy_from_slice(&pixels);
                Ok(())
            })
            .expect("frame published");
    }
    let frame = pool.lock().unwrap().latest().expect("latest frame");
    let icon = Arc::new(
        Icon::bgra(
            8,
            8,
            {
                let mut p = vec![0u8; 8 * 8 * 4];
                for px in p.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&[255, 0, 0, 255]);
                }
                p
            },
            8,
        )
        .expect("icon"),
    );
    let mut tracker = Tracker::start(
        track_handle,
        icon,
        bounds,
        &frame,
        (12, 12),
        TrackPolicy {
            speed_px_s: 1_000,
            max_gap_us: 1_000_000,
            max_age_us: 1_000_000,
            max_error_px: 2,
        },
        Method::LastPosition,
        None,
    )
    .expect("tracker");
    world.host.tools_mut().bind_track("t1", tracker.reference());
    let turn = world.turn();
    let (round, _reply) = world
        .host
        .signal_tool("track", &turn, json!({"track":"t1"}), NOW + 1)
        .expect("track accepted");
    assert!(
        pump_until(&mut world, |world| {
            world.acts().len() == 1 && world.host.rounds().get(round).is_none()
        }),
        "track click reaches the device and its round settles"
    );
    let events = world.host.bus().snapshot(0);
    let unsettled: Vec<_> = events
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("tool.receipt_unsettled".to_owned()))
        .collect();
    assert!(
        unsettled.is_empty(),
        "a successful track click has no pending any receipt and must not emit tool.receipt_unsettled: {unsettled:?}"
    );
    // And the real any-click unknown-reservation path still emits the event
    // (covered as a dedicated control in audit_missing_id_must_not_click).
    world.host.kernel_mut().fail(turn);
}
