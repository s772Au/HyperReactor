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
        any_lifecycle::{AnyTaskDecision, AnyTaskRefusal},
        audit_index::AuditIndex,
        program::tools::task_hash,
        testing::{RecordingDevice, scene},
    },
    obs::EventKind,
    roi::Roi,
    targets::{QuarantineReason, Resolution, Scene, TaskKey},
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
        Self::open(Default::default(), None)
    }

    fn open(mut config: hyperreactor_kernel::host::config::HostConfig, restored: Option<Handle>) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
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
        let mut host = Host::try_new(config, deps).expect("start a tool host");
        // A model Trigger stands in for the caller of the tool.
        let mut caller = TriggerConfig::default();
        caller.source.kind = SourceKind::External;
        caller.source.external = Some(ExternalSpec {
            channel: "caller".to_owned(),
        });
        caller.target.kind = TargetKind::Llm;
        caller.limits.budget.rpm_class = RpmClass::Shared;
        caller.limits.expires_at_us = Some(u64::MAX / 2);
        let caller = restored.unwrap_or_else(|| host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(caller), NOW)
            .expect("the caller instance"));
        if restored.is_none() {
            assert!(host.tool_handle("any").is_some());
            assert!(host.tool_handle("track").is_some());
        }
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

#[cfg(feature = "sqlite")]
fn durable_tools() -> (std::path::PathBuf, hyperreactor_kernel::host::config::HostConfig) {
    use hyperreactor_kernel::host::config::{ArchiveMode, CheckpointMode, HostConfig};
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("hr-tools-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut cfg = HostConfig::default();
    cfg.archive.mode = Some(ArchiveMode::Durable);
    cfg.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    cfg.checkpoint.mode = CheckpointMode::Durable;
    cfg.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    cfg.tools.any_slot = Some(3);
    cfg.tools.track_slot = Some(5);
    (dir, cfg)
}

#[test]
#[cfg(feature = "sqlite")]
fn durable_tool_feeds_wait_for_their_own_explicit_resume() {
    use hyperreactor_kernel::adapter::DeviceRequest;
    let requests = |world: &World| {
        let log = world.device.requests();
        let candidates = log.iter().filter(|(_, r, _)| matches!(r, DeviceRequest::Candidates { .. })).count();
        let captures = log.iter().filter(|(_, r, _)| matches!(r, DeviceRequest::Capture(_))).count();
        (candidates, captures)
    };
    for (first, second, expected) in [("any", "track", (1, 0)), ("track", "any", (0, 1))] {
        let (dir, mut cfg) = durable_tools();
        cfg.tools.candidates.enabled = true;
        cfg.tools.vision.enabled = true;
        let mut original = World::open(cfg.clone(), None);
        let caller = original.caller;
        original.host.checkpoint_now().unwrap();
        drop(original);

        let mut world = World::open(cfg, Some(caller));
        for _ in 0..50 { world.step(); }
        assert_eq!(requests(&world), (0, 0), "paused bindings cannot start a feed");
        assert_ne!(world.host.next_wake_us(), Some(world.clock.now() + 1));
        let h = world.host.tool_handle(first).unwrap();
        world.host.resume_recovered(h).unwrap();
        world.step();
        assert_eq!(requests(&world), expected, "resumed {first} only");
        let h = world.host.tool_handle(second).unwrap();
        world.host.resume_recovered(h).unwrap();
        world.step();
        assert_eq!(requests(&world), (1, 1));
        assert!(world.acts().is_empty());
        drop(world);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
#[cfg(feature = "sqlite")]
fn an_interrupted_final_tool_call_drops_only_its_own_binding() {
    use hyperreactor_kernel::contract::{ConfigVersion, Status};
    let (dir, cfg) = durable_tools();
    let mut world = World::open(cfg.clone(), None);
    let caller = world.caller;
    let any = world.host.tool_handle("any").unwrap();
    let track = world.host.tool_handle("track").unwrap();
    let mut limit = (**world.host.kernel().config(any).unwrap()).clone();
    limit.limits.max_fires = Some(1);
    world
        .host
        .kernel_mut()
        .replace_config(any, Arc::new(limit), ConfigVersion::new(2).unwrap(), NOW)
        .unwrap();
    world.candidates();
    let turn = world.turn();
    let call = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task": "last", "count": 1}),
            world.clock.now(),
        )
        .unwrap();
    let state = world.host.kernel().state(any).unwrap();
    assert_eq!(state.fires(), 1);
    assert_eq!(state.inflight(), 1);
    world.host.checkpoint_now().unwrap();
    drop((call, turn, world));

    let mut restarted = World::open(cfg, Some(caller));
    assert_eq!(
        restarted.host.kernel().state(any).unwrap().status(),
        Status::Exhausted
    );
    assert!(restarted.host.resume_recovered(any).is_err());
    assert!(restarted.host.tool_handle("any").is_none());
    assert_eq!(restarted.host.tool_handle("track"), Some(track));
    restarted.host.resume_recovered(track).unwrap();
    assert!(restarted.acts().is_empty());
    drop(restarted);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[cfg(feature = "sqlite")]
fn durable_tool_handles_resume_the_original_generations_and_accept_fresh_work() {
    use hyperreactor_kernel::contract::Status;
    let (dir, cfg) = durable_tools();
    let mut world = World::open(cfg.clone(), None);
    let caller = world.caller;
    let any = world.host.tool_handle("any").unwrap();
    let track = world.host.tool_handle("track").unwrap();
    world.candidates();
    world.host.checkpoint_now().unwrap();
    drop(world);

    let mut world = World::open(cfg, Some(caller));
    assert!(world.host.tools().candidates().is_none(), "restore bindings without old observations");
    for (name, h) in [("any", any), ("track", track)] {
        assert_eq!(world.host.kernel().state(h).unwrap().status(), Status::Paused);
        assert_eq!(world.host.tool_handle(name), Some(h));
    }
    assert!(world.acts().is_empty());
    world.host.resume_recovered(caller).unwrap();
    let paused = world.turn();
    assert!(world.host.signal_tool("any", &paused, json!({"task":"paused","count":1}), NOW).is_none());
    world.host.kernel_mut().fail(paused);
    assert_eq!(world.host.kernel().state(any).unwrap().fires(), 0);
    world.host.resume_recovered(any).unwrap();
    world.host.resume_recovered(track).unwrap();
    assert_eq!(world.host.deliver(Event::Signal { name: "any".into() }, NOW), 0);
    assert!(world.acts().is_empty());
    world.candidates();
    let turn = world.turn();
    let (_, reply) = world.host.signal_tool("any", &turn, json!({"task":"after-restart","count":1}), NOW + 1)
        .expect("a new handle-addressed call is accepted");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !world.host.rounds().is_empty() {
        assert!(std::time::Instant::now() < deadline, "tool did not settle");
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(reply.poll(world.host.kernel(), &turn),
        hyperreactor_kernel::signals::Poll::Returned(value) if value["task"] == "after-restart"));
    assert_eq!(world.acts().len(), 1);
    assert_eq!(world.acts()[0].op, ActOp::Click);
    world.host.kernel_mut().fail(turn);
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[cfg(feature = "sqlite")]
fn restoring_the_same_caller_does_not_undo_an_entry_revocation() {
    let (dir, cfg) = durable_tools();
    let mut original = World::open(cfg.clone(), None);
    let caller = original.caller;
    let any = original.host.tool_handle("any").unwrap();
    let entry = original.host.kernel().target(any).unwrap();
    assert!(original.host.kernel_mut().set_call_grant(caller, entry, false));
    original.host.checkpoint_now().unwrap();
    drop(original);

    let mut world = World::open(cfg, Some(caller));
    world.host.resume_recovered(caller).unwrap();
    world.host.resume_recovered(any).unwrap();
    world.candidates();
    let turn = world.turn();
    let args = json!({"task":"restored","count":1});
    assert!(world.host.signal_tool("any", &turn, args.clone(), NOW).is_none(),
        "resuming the caller and service must not grant the revoked entry");
    assert_eq!(world.host.kernel().state(any).unwrap().fires(), 0);
    assert!(world.acts().is_empty());
    let entry = world.host.kernel().target(any).unwrap();
    assert!(world.host.kernel_mut().set_call_grant(caller, entry, true));
    let (_, reply) = world.host.signal_tool("any", &turn, args, NOW + 1).unwrap();
    assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
    assert!(matches!(reply.poll(world.host.kernel(), &turn),
        hyperreactor_kernel::signals::Poll::Returned(value) if value["task"] == "restored"));
    assert_eq!(world.acts().len(), 1);
    world.host.kernel_mut().fail(turn);
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn host_tool_calls_do_not_leave_a_standing_grant_on_success_or_refusal() {
    use hyperreactor_kernel::contract::ConfigVersion;

    for accepted in [false, true] {
        let mut world = World::new();
        world.candidates();
        let any = world.host.tool_handle("any").unwrap();
        let target = world.host.kernel().target(any).unwrap();
        let turn = world.turn();
        let set_enabled = |host: &mut Host, enabled, version| {
            let mut config = (**host.kernel().config(any).unwrap()).clone();
            config.lifecycle.enabled = enabled;
            host.kernel_mut().replace_config(
                any, Arc::new(config), ConfigVersion::new(version).unwrap(), NOW,
            ).unwrap();
        };
        if !accepted {
            set_enabled(&mut world.host, false, 2);
        }
        let args = json!({"task":"scope","count":1});
        let result = world.host.signal_tool("any", &turn, args.clone(), NOW);
        assert_eq!(result.is_some(), accepted);
        if let Some((_, reply)) = result {
            assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
            assert!(matches!(reply.poll(world.host.kernel(), &turn),
                hyperreactor_kernel::signals::Poll::Returned(value) if value["task"] == "scope"));
        } else {
            set_enabled(&mut world.host, true, 3);
        }
        assert_eq!(world.acts().len(), usize::from(accepted));
        let now = world.clock.now();
        // The raw call has no host binding check and needs a standing grant.
        let kernel = world.host.kernel_mut();
        assert!(kernel.call(&turn, any, args.clone(), now, |_, _| true, || true).is_none(),
            "host call leaked a grant, accepted={accepted}");
        assert!(kernel.set_call_grant(turn.source(), target, true));
        let (child, _) = kernel.call(&turn, any, args, now, |_, _| true, || true)
            .expect("the same route works with an explicit grant");
        kernel.fail(child);
        kernel.fail(turn);
    }
}

#[test]
fn host_tool_binding_respects_an_explicit_entry_revocation_until_regrant() {
    let mut world = World::new();
    world.candidates();
    let any = world.host.tool_handle("any").unwrap();
    let target = world.host.kernel().target(any).unwrap();
    let turn = world.turn();
    let args = json!({"task":"revoked","count":1});
    assert!(world.host.kernel_mut().set_call_grant(turn.source(), target, true));
    assert!(world.host.kernel_mut().set_call_grant(turn.source(), target, false));
    assert!(world.host.signal_tool("any", &turn, args.clone(), NOW).is_none());
    assert!(world.acts().is_empty());
    assert_eq!(world.host.kernel().state(any).unwrap().fires(), 0);
    assert!(world.host.kernel_mut().set_call_grant(turn.source(), target, true));
    let (_, reply) = world.host.signal_tool("any", &turn, args.clone(), NOW + 1).unwrap();
    assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
    assert!(matches!(reply.poll(world.host.kernel(), &turn),
        hyperreactor_kernel::signals::Poll::Returned(value) if value["task"] == "revoked"));
    assert_eq!(world.acts().len(), 1);
    let now = world.clock.now();
    let kernel = world.host.kernel_mut();
    let (child, _) = kernel.call(&turn, any, args, now, |_, _| true, || true)
        .expect("the host call preserved the explicit grant");
    kernel.fail(child);
    kernel.fail(turn);
}

#[test]
fn draining_the_caller_does_not_clear_an_explicit_entry_revocation() {
    let mut world = World::new();
    world.candidates();
    let turn = world.turn();
    let any = world.host.tool_handle("any").unwrap();
    let entry = world.host.kernel().target(any).unwrap();
    let kernel = world.host.kernel_mut();
    assert!(kernel.set_call_grant(turn.source(), entry, false));
    assert!(kernel.revoke(None, turn.source(), Rights::FIRE, |_, _, _| true));
    assert!(kernel.permits(turn.source(), Rights::SIGNAL));
    assert!(!kernel.permits(turn.source(), Rights::FIRE));
    let args = json!({"task":"retiring","count":1});
    assert!(world.host.signal_tool("any", &turn, args, NOW).is_none());
    assert_eq!(world.host.kernel().state(any).unwrap().fires(), 0);
    assert!(world.acts().is_empty());
    world.host.kernel_mut().fail(turn);

    // A new caller generation in the same slot starts with its own policy.
    let next = register_external_model(&mut world.host, world.caller.slot(), "replacement", NOW);
    assert_ne!(next, world.caller);
    let turn = turn_for(&mut world, next, "replacement");
    let (_, reply) = world.host.signal_tool(
        "any", &turn, json!({"task":"replacement","count":1}), NOW,
    ).unwrap();
    assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
    assert!(matches!(reply.poll(world.host.kernel(), &turn),
        hyperreactor_kernel::signals::Poll::Returned(value) if value["task"] == "replacement"));
    assert_eq!(world.acts().len(), 1);
    world.host.kernel_mut().fail(turn);
}

#[test]
fn rebinding_a_tool_name_cannot_reopen_a_blocked_builtin() {
    use hyperreactor_kernel::contract::config::{
        KERNEL_PROGRAM_ID, ProgramRef, RenewMode, SignalSpec,
    };
    use hyperreactor_kernel::{entries::Builtin, triggers::Target};

    let mut world = World::new();
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec { name: "*".into() });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: KERNEL_PROGRAM_ID,
        version: None,
        function: "move".into(),
    });
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    let target = world.host.register(2, Ring::Reactor, Rights::ALL, Arc::new(config), NOW).unwrap();
    let turn = world.turn();
    let entry = Target::Kernel(Builtin::Move);
    let args = json!({"x":10,"y":20,"restore":false});
    assert!(world.host.kernel_mut().set_call_grant(turn.source(), entry, false));
    world.host.bind_tool_handle("move-alias", target);
    assert!(world.host.signal_tool("move-alias", &turn, args.clone(), NOW).is_none());
    assert_eq!(world.host.kernel().state(target).unwrap().fires(), 0);
    assert!(world.acts().is_empty());
    assert!(world.host.kernel_mut().set_call_grant(turn.source(), entry, true));
    assert!(world.host.signal_tool("move-alias", &turn, args, NOW).is_some());
    assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
    assert_eq!(world.acts().len(), 1);
    world.host.kernel_mut().fail(turn);
}

#[test]
fn routed_tool_reply_remains_fenced_across_explicit_grant_changes() {
    use hyperreactor_kernel::signals::Poll;
    for promote_first in [false, true] {
        let mut world = World::new();
        world.candidates();
        world.device.hold_acts(true);
        let turn = world.turn();
        let any = world.host.tool_handle("any").unwrap();
        let entry = world.host.kernel().target(any).unwrap();
        let (_, reply) = world.host.signal_tool(
            "any", &turn, json!({"task":"pending","count":1}), NOW,
        ).unwrap();
        assert!(pump_until(&mut world, |w| w.device.held() == 1));
        assert_eq!(reply.poll(world.host.kernel(), &turn), Poll::Pending);
        let kernel = world.host.kernel_mut();
        if promote_first {
            assert!(kernel.set_call_grant(turn.source(), entry, true));
            assert_eq!(reply.poll(kernel, &turn), Poll::Pending);
        }
        assert!(kernel.set_call_grant(turn.source(), entry, false));
        assert!(kernel.set_call_grant(turn.source(), entry, true));
        assert_eq!(reply.poll(kernel, &turn), Poll::Cancelled);
        world.device.start_acts();
        assert!(pump_until(&mut world, |w| w.host.rounds().is_empty()));
        assert_eq!(reply.poll(world.host.kernel(), &turn), Poll::Cancelled);
        assert_eq!(world.acts().len(), 1);
        world.host.kernel_mut().fail(turn);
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
    // A legacy binding without call_only must still fail at dispatch.
    let mut world = World::new();
    world.candidates();
    let handle = world.host.tool_handle("any").expect("the any Trigger");
    let now = world.clock.now();
    let mut legacy = (**world.host.kernel().config(handle).unwrap()).clone();
    legacy.source.call_only = None;
    world.host.kernel_mut().replace_config(handle, Arc::new(legacy),
        hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(), now).unwrap();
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
    assert!(turns.is_empty(), "broadcast must skip the tool during matching");
    for name in ["any", "track", "*"] {
        assert_eq!(world.host.deliver(Event::Signal { name: name.into() }, now), 0);
    }
    for name in ["any", "track"] {
        let handle = world.host.tool_handle(name).unwrap();
        assert!(world.host.kernel().config(handle).unwrap().source.is_call_only());
        assert_eq!(world.host.kernel().state(handle).unwrap().fires(), 0);
        assert_eq!(world.host.kernel().event_ledger(handle).unwrap().offered, 0);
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
    assert!(world.host.bus().snapshot(0).iter().all(|event| event.kind != EventKind::RoundAborted));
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
    let tracker = Tracker::start(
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

// ---------------------------------------------------------------------------
// AnyMatching host task lifecycle: explicit disposition, timeout sweep, refresh.
// ---------------------------------------------------------------------------

fn lifecycle_task(name: &str) -> TaskKey {
    TaskKey { scope: 0, id: task_hash(name) }
}

fn lifecycle_events(world: &World, name: &str) -> Vec<serde_json::Value> {
    world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other(name.to_owned()))
        .map(|event| event.data)
        .collect()
}

#[test]
fn any_success_stays_deduplicated_until_an_authorized_host_operator_confirms_the_task() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"confirm-lifecycle","count":1}));
    assert_eq!(world.acts().len(), 1);
    let task = lifecycle_task("confirm-lifecycle");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (1, 0, 0), "{stats:?}");

    // A successful stream consumes its member but does not confirm the task.
    // Existing contract: another call with the same task key takes the next
    // unconsumed member, never the already consumed one. Auto-confirming would
    // have cleared the key and incorrectly offered Go again here.
    selector_send(&mut world, json!({"task":"confirm-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "same task takes another member after a consumed member");
    assert_eq!(acts[0].at.as_ref().unwrap().x, 120.0, "first call took Go");
    assert_eq!(acts[1].at.as_ref().unwrap().x, 320.0, "second call took the unconsumed Stop");
    assert_ne!(acts[1].at, acts[0].at, "the consumed member was not served again");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (2, 0, 0), "{stats:?}");
    let operator = world
        .host
        .authorize_any_task_operator("operator-a")
        .expect("a valid bounded actor token");
    assert_eq!(
        world.host.authorize_any_task_operator("not a token"),
        Err(AnyTaskRefusal::InvalidActor)
    );
    assert_eq!(
        world.host.any_task_confirm(&operator, task, world.clock.now()),
        Ok(AnyTaskDecision::Confirmed { consumed: 2 }),
    );
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert_eq!(stats.last_active_us, None, "the confirmed key was reaped");
    assert_eq!(world.acts().len(), 2, "confirmation itself never sends an effect");
    let events = lifecycle_events(&world, "tool.task_confirmed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["actor"], json!("operator-a"));
    assert_eq!(events[0]["task_scope"], json!(task.scope));
    assert_eq!(events[0]["task_id"], json!(task.id));
    assert_eq!(events[0]["consumed"], json!(2));
    assert_eq!(
        world.host.any_task_confirm(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::NothingToConfirm)
    );

    // Only after the operator called confirm may the same key name a new task
    // and make the previously consumed first member eligible again.
    selector_send(&mut world, json!({"task":"confirm-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 3, "the new logical task selected the member explicitly again");
    assert_eq!(acts[2].at, acts[0].at, "the explicit new task clicked the same first member");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
}

#[test]
fn any_uncertain_receipt_quarantines_and_only_an_explicit_release_reselects_without_replay() {
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::uncertain(
            "the receipt was lost",
        )]);
    selector_send(&mut world, json!({"task":"resolve-lifecycle","count":1}));
    let task = lifecycle_task("resolve-lifecycle");
    assert_eq!(world.acts().len(), 1);
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 1, 0), "{stats:?}");
    let quarantined = world.host.any_task_quarantined(task);
    assert_eq!(quarantined.len(), 1);
    let member = quarantined[0];
    assert_eq!(member.reason, QuarantineReason::Uncertain);
    assert_eq!((member.id.object, member.id.generation), (1, 1));
    assert_eq!(world.host.any_quarantined(), vec![(task, member)]);
    let events = lifecycle_events(&world, "tool.quarantined");
    assert_eq!(events.len(), 1, "quarantine is announced once: {events:?}");
    assert_eq!(events[0]["task_scope"], json!(task.scope));
    assert_eq!(events[0]["task_id"], json!(task.id));
    assert_eq!(events[0]["member_namespace"], json!(member.id.namespace));
    assert_eq!(events[0]["member_object"], json!(member.id.object));
    assert_eq!(events[0]["member_generation"], json!(member.id.generation));
    assert_eq!(events[0]["quarantine_reason"], json!("uncertain"));
    assert_eq!(events[0]["since_us"], json!(member.since_us));

    let operator = world
        .host
        .authorize_any_task_operator("operator-b")
        .expect("operator capability");
    let resolved = world.host.any_task_resolve_quarantine(
        &operator,
        task,
        member.id,
        Resolution::Released,
        world.clock.now(),
    );
    assert_eq!(resolved, Ok(AnyTaskDecision::QuarantineResolved { resolution: Resolution::Released }));
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert!(world.host.any_task_quarantined(task).is_empty());
    assert!(world.host.any_quarantined().is_empty());
    assert_eq!(world.acts().len(), 1, "resolution never automatically replays the uncertain effect");
    let decisions = lifecycle_events(&world, "tool.quarantine_resolved");
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["actor"], json!("operator-b"));
    assert_eq!(decisions[0]["member_object"], json!(member.id.object));
    assert_eq!(decisions[0]["quarantine_reason"], json!("uncertain"));
    assert_eq!(decisions[0]["resolution"], json!("released"));
    assert_eq!(decisions[0]["since_us"], json!(member.since_us));
    // Actual host events must survive AuditIndex projection with the exact
    // cause and failure classification used by audit query / durable journal.
    let mut audit = AuditIndex::new(64);
    for event in world.host.bus().snapshot(0) {
        audit.record(&event);
    }
    let records = audit.snapshot();
    let quarantined_record = records
        .iter()
        .find(|record| record.kind == "tool.quarantined")
        .expect("quarantine event was projected");
    assert!(quarantined_record.failure, "quarantine is an uncertain failure: {quarantined_record:?}");
    assert_eq!(quarantined_record.data["quarantine_reason"], json!("uncertain"));
    assert_eq!(quarantined_record.data["task_id"], json!(task.id));
    assert_eq!(quarantined_record.data["since_us"], json!(member.since_us));
    let resolved_record = records
        .iter()
        .find(|record| record.kind == "tool.quarantine_resolved")
        .expect("resolution event was projected");
    assert!(!resolved_record.failure);
    assert_eq!(resolved_record.data["quarantine_reason"], json!("uncertain"));
    assert_eq!(resolved_record.data["resolution"], json!("released"));
    assert_eq!(resolved_record.data["actor"], json!("operator-b"));
    assert_eq!(resolved_record.data["since_us"], json!(member.since_us));
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &operator,
            task,
            member.id,
            Resolution::Released,
            world.clock.now(),
        ),
        Err(AnyTaskRefusal::NotQuarantined),
    );
    assert_eq!(lifecycle_events(&world, "tool.quarantine_resolved").len(), 1);

    // A later explicit invocation may choose the released member again. This is
    // a new operator-sanctioned attempt, not an automatic retry at resolution time.
    selector_send(&mut world, json!({"task":"resolve-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the next explicit call selected again");
    assert_eq!(acts[1].at, acts[0].at, "the released first member is eligible again");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
}

#[test]
fn any_quarantine_requires_this_hosts_operator_and_consumed_resolution_keeps_deduplication() {
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::uncertain(
            "the receipt was lost",
        )]);
    selector_send(&mut world, json!({"task":"guarded-lifecycle","count":1}));
    let task = lifecycle_task("guarded-lifecycle");
    let member = world.host.any_task_quarantined(task)[0];
    assert_eq!(world.acts().len(), 1);

    let operator = world
        .host
        .authorize_any_task_operator("operator-b")
        .expect("operator capability");
    let mut outsider_world = World::new();
    let outsider = outsider_world
        .host
        .authorize_any_task_operator("outsider")
        .expect("another host capability");
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &outsider,
            task,
            member.id,
            Resolution::Released,
            world.clock.now(),
        ),
        Err(AnyTaskRefusal::Unauthorized),
        "a capability minted by another host is not this host operator",
    );
    assert_eq!(world.host.any_task_stats(task).quarantined, 1);
    assert_eq!(world.acts().len(), 1);
    assert!(lifecycle_events(&world, "tool.quarantine_resolved").is_empty());

    let copy = operator.clone();
    assert!(world.host.revoke_any_task_operator(&operator));
    assert!(!world.host.revoke_any_task_operator(&operator));
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &copy,
            task,
            member.id,
            Resolution::Released,
            world.clock.now(),
        ),
        Err(AnyTaskRefusal::Unauthorized),
        "revocation applies to every clone of the capability",
    );
    assert_eq!(world.host.any_task_stats(task).quarantined, 1);
    assert!(lifecycle_events(&world, "tool.quarantine_resolved").is_empty());

    let operator = world
        .host
        .authorize_any_task_operator("operator-b")
        .expect("a fresh operator capability");
    assert_eq!(
        world.host.any_task_resolve_quarantine(
            &operator,
            task,
            member.id,
            Resolution::Consumed,
            world.clock.now(),
        ),
        Ok(AnyTaskDecision::QuarantineResolved { resolution: Resolution::Consumed }),
    );
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (1, 0, 0), "{stats:?}");
    assert_eq!(world.acts().len(), 1, "Consumed records what happened without replaying it");

    // Consumed keeps the first member deduplicated: the next explicit call
    // skips it and chooses the second listed member.
    selector_send(&mut world, json!({"task":"guarded-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2);
    let second = acts[1].at.as_ref().expect("a coordinate click");
    assert_eq!(second.x, 320.0, "the consumed first member was not operated again");
    assert_eq!(world.host.any_task_stats(task).consumed, 2);
}

#[test]
fn any_release_task_clears_both_sets_only_after_an_explicit_authorized_release() {
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::uncertain(
            "the receipt was lost",
        )]);
    selector_send(&mut world, json!({"task":"release-lifecycle","count":1}));
    // The quarantined first member is skipped; the second is consumed.
    selector_send(&mut world, json!({"task":"release-lifecycle","count":1}));
    assert_eq!(world.acts().len(), 2);
    let task = lifecycle_task("release-lifecycle");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (1, 1, 0), "{stats:?}");
    let operator = world
        .host
        .authorize_any_task_operator("operator-c")
        .expect("operator capability");
    assert_eq!(
        world.host.any_task_confirm(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::Quarantined),
        "a task with an undecided member cannot be confirmed",
    );
    let after_refusal = world.host.any_task_stats(task);
    assert_eq!(
        (after_refusal.consumed, after_refusal.quarantined, after_refusal.held),
        (1, 1, 0),
        "a refused confirmation leaves the ledger untouched",
    );
    assert_eq!(
        world.host.any_task_release(&operator, task, world.clock.now()),
        Ok(AnyTaskDecision::Released { consumed: 1, quarantined: 1 }),
    );
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert_eq!(world.acts().len(), 2, "releasing a task never sends or replays an effect");
    let events = lifecycle_events(&world, "tool.task_released");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["actor"], json!("operator-c"));
    assert_eq!(events[0]["consumed"], json!(1));
    assert_eq!(events[0]["quarantined"], json!(1));
    assert_eq!(
        world.host.any_task_confirm(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::NothingToConfirm),
    );
    assert_eq!(
        world.host.any_task_release(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::NothingToRelease),
    );

    selector_send(&mut world, json!({"task":"release-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 3, "only the next explicit call can select released work again");
    assert_eq!(acts[2].at, acts[0].at, "the first member is eligible after the whole-key release");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
}

#[test]
fn any_live_in_flight_lease_refuses_release_and_host_step_sweeps_it_into_quarantine() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let operator = world
        .host
        .authorize_any_task_operator("operator-d")
        .expect("operator capability");
    let turn = world.turn();
    let now = world.clock.now();
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"held-lifecycle","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the any tool round starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the started device action is held without a report",
    );
    let task = lifecycle_task("held-lifecycle");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 1), "{stats:?}");
    assert_eq!(
        world.host.any_task_confirm(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::InFlight),
    );
    assert_eq!(
        world.host.any_task_release(&operator, task, world.clock.now()),
        Err(AnyTaskRefusal::InFlight),
        "the host refuses to free a key while its effect may still land",
    );
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 1), "{stats:?}");
    assert_eq!(world.acts().len(), 1);

    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the held tool round has its kernel stream");
    let reservation = set.reservation(stream).expect("the live reservation is recorded");
    assert_eq!(
        reservation.state,
        hyperreactor_kernel::targets::ReservationState::Started,
        "the device accepted the start but has not reported",
    );
    let expires = reservation.expires_us;
    let wake = world.host.next_wake_us().expect("a lease expiry must wake the idle host");
    assert!(wake <= expires, "host wake {wake} must be no later than lease expiry {expires}");

    let delta = expires.saturating_sub(world.clock.now());
    let late = world.clock.advance(delta);
    assert_eq!(late, expires);
    world.host.step(late);
    let after = world.host.any_task_stats(task);
    assert_eq!(
        (after.consumed, after.quarantined, after.held),
        (0, 1, 0),
        "the host pass swept the expired started lease into quarantine: {after:?}",
    );
    let quarantined = world.host.any_task_quarantined(task);
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].reason, QuarantineReason::NoDeviceReport);
    assert_eq!(quarantined[0].id.object, 1);
    assert_eq!(quarantined[0].since_us, late);
    let events = lifecycle_events(&world, "tool.quarantined");
    assert_eq!(events.len(), 1, "the sweep announced the new quarantine: {events:?}");
    assert_eq!(events[0]["quarantine_reason"], json!("no_device_report"));
    assert_eq!(events[0]["since_us"], json!(late));
    assert_eq!(events[0]["member_object"], json!(1));
    assert_eq!(events[0]["task_id"], json!(task.id));
    assert_eq!(world.acts().len(), 1, "sweeping neither retries nor replays the action");
    world.host.kernel_mut().fail(turn);
}

#[test]
fn any_host_refresh_observes_absence_gaps_and_a_new_scene_never_reuses_the_old_ledger() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"refresh-lifecycle","count":1}));
    assert_eq!(world.acts().len(), 1);
    let task = lifecycle_task("refresh-lifecycle");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);

    // Same scene. Member 1 is absent from one accepted DOM observation and
    // comes back without a generation bump. The host pass between observations
    // must remember the gap so consumed bookkeeping cannot block a new member.
    let only_second = vec![roi_candidate(2, 300, 200, 40, 20)];
    world.host.tools_mut().set_candidates(
        &only_second,
        Scene { namespace: 0, epoch: 1 },
        world.clock.now(),
        1.0,
    );
    world.step();
    assert_eq!(
        world.host.any_task_stats(task).consumed,
        1,
        "absence alone does not invent a new member, but the host observed the gap",
    );
    world.candidates();
    world.step();
    assert_eq!(
        world.host.any_task_stats(task).consumed,
        0,
        "the reappeared identity is a new member after an observed absence",
    );
    assert_eq!(world.acts().len(), 1, "refresh alone never clicks");
    selector_send(&mut world, json!({"task":"refresh-lifecycle","count":1}));
    let acts = world.acts();
    assert_eq!(acts.len(), 2, "the refreshed ledger permits the newly appeared member");
    assert_eq!(acts[1].at.as_ref().unwrap().x, 120.0, "the returned first member was selected");

    // New Scene resets the ledger on the refresh triggered by the new listing.
    let epoch_two = vec![roi_candidate(1, 100, 100, 40, 20), roi_candidate(2, 300, 200, 40, 20)];
    world.host.tools_mut().set_candidates(
        &epoch_two,
        Scene { namespace: 0, epoch: 2 },
        world.clock.now(),
        1.0,
    );
    world.step();
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert_eq!(world.acts().len(), 2, "the scene refresh alone never clicks");
    selector_send(&mut world, json!({"task":"refresh-lifecycle","count":1}));
    assert_eq!(world.acts().len(), 3, "a new scene shares no deduplication with the old one");
}

#[test]
fn any_idle_task_ttl_is_offered_to_the_host_and_reclaimed_by_sweep() {
    let mut world = World::new();
    world.candidates();
    selector_send(&mut world, json!({"task":"idle-lifecycle","count":1}));
    let task = lifecycle_task("idle-lifecycle");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (1, 0, 0), "{stats:?}");
    assert_eq!(world.acts().len(), 1);
    let last_active = stats.last_active_us.expect("the consumed key records activity");
    let due = last_active + 60_000_001;
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    assert_eq!(
        set.next_deadline_us(last_active),
        Some(due),
        "the idle consumed key deadline is derived from its last activity and 60 s TTL",
    );
    let wake = world.host.next_wake_us().expect("the idle task TTL offers a host wake");
    assert!(wake <= due, "host wake {wake} must be no later than idle task deadline {due}");

    // A fresh listing at the due instant keeps a later explicit call inside
    // max_age after the host sweep has reclaimed the idle consumed identity.
    world.clock.set(due);
    world.candidates();
    world.host.step(due);
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert_eq!(stats.last_active_us, None);
    assert_eq!(world.acts().len(), 1, "the sweeper never acts on its own");
    selector_send(&mut world, json!({"task":"idle-lifecycle","count":1}));
    assert_eq!(world.acts().len(), 2, "a later explicit call can select again after idle expiry");
    assert_eq!(world.host.any_task_stats(task).consumed, 1);
}

#[test]
fn any_release_at_exact_expiry_announces_quarantine_before_absorbing_the_entry() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let operator = world
        .host
        .authorize_any_task_operator("operator-release-race")
        .expect("operator capability");
    let turn = world.turn();
    let now = world.clock.now();
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"release-race","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the any tool round starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the started action is held without a device report",
    );
    let task = lifecycle_task("release-race");
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the held tool round has its kernel stream");
    let expires = set.reservation(stream).expect("the live reservation is recorded").expires_us;
    assert!(world.clock.now() < expires);
    // The operator arrives at the exact expiry instant, before any Host::step.
    world.clock.set(expires);
    assert_eq!(world.host.any_task_stats(task).held, 1, "reads do not apply expiry");
    let released = world.host.any_task_release(&operator, task, expires);
    assert_eq!(
        released,
        Ok(AnyTaskDecision::Released { consumed: 0, quarantined: 1 }),
        "expiry is applied first, then the whole-key release absorbs the new quarantine",
    );
    let snapshot = world.host.bus().snapshot(0);
    let quarantine_pos = snapshot
        .iter()
        .position(|event| event.kind == EventKind::Other("tool.quarantined".to_owned()))
        .expect("expiry queued its quarantine transition");
    let release_pos = snapshot
        .iter()
        .position(|event| event.kind == EventKind::Other("tool.task_released".to_owned()))
        .expect("release emitted its own decision");
    assert!(
        quarantine_pos < release_pos,
        "expiry transition must be observable before the absorbing release decision",
    );
    let quarantined = lifecycle_events(&world, "tool.quarantined");
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0]["quarantine_reason"], json!("no_device_report"));
    assert_eq!(quarantined[0]["since_us"], json!(expires));
    assert_eq!(quarantined[0]["member_object"], json!(1));
    assert_eq!(quarantined[0]["task_id"], json!(task.id));
    let decision = lifecycle_events(&world, "tool.task_released");
    assert_eq!(decision.len(), 1);
    assert_eq!(decision[0]["actor"], json!("operator-release-race"));
    assert_eq!(decision[0]["consumed"], json!(0));
    assert_eq!(decision[0]["quarantined"], json!(1));
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert!(world.host.any_quarantined().is_empty());
    assert!(set.reservation(stream).is_none(), "the expired reservation was settled");
    assert_eq!(world.acts().len(), 1, "the operator decision never replays the held action");
    world.host.kernel_mut().fail(turn);
}

#[test]
fn any_resolve_at_exact_expiry_keeps_reason_and_entry_time_after_announcing_quarantine() {
    for resolution in [Resolution::Released, Resolution::Consumed] {
        let mut world = World::new();
        world.candidates();
        world.device.hold_acts(true);
        let actor = "operator-resolve-race";
        let operator = world
            .host
            .authorize_any_task_operator(actor)
            .expect("operator capability");
        let turn = world.turn();
        let now = world.clock.now();
        let (round, _reply) = world
            .host
            .signal_tool(
                "any",
                &turn,
                json!({"task":"resolve-race","count":1,"selector":{"ids":[1]}}),
                now + 1,
            )
            .expect("the any tool round starts");
        assert!(
            pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
            "the started action is held without a device report",
        );
        let task = lifecycle_task("resolve-race");
        let region = world.host.scene().viewport_roi().expect("a viewport");
        let age = world.host.candidate_max_age_us();
        let set = world.host.tools_mut().any_set(region, age);
        let stream = world
            .host
            .rounds()
            .get(round)
            .and_then(|state| state.stream)
            .expect("the held tool round has its kernel stream");
        let reservation = set.reservation(stream).expect("the live reservation is recorded");
        let expires = reservation.expires_us;
        assert!(world.clock.now() < expires);
        world.clock.set(expires);
        assert!(
            world.host.any_task_quarantined(task).is_empty(),
            "expiry has not yet run before the operator call",
        );
        let resolved = world.host.any_task_resolve_quarantine(
            &operator,
            task,
            reservation.member,
            resolution,
            expires,
        );
        assert_eq!(resolved, Ok(AnyTaskDecision::QuarantineResolved { resolution }), "{resolution:?}");
        let stats = world.host.any_task_stats(task);
        let expected_consumed = match resolution {
            Resolution::Released => 0,
            Resolution::Consumed => 1,
        };
        assert_eq!(
            (stats.consumed, stats.quarantined, stats.held),
            (expected_consumed, 0, 0),
            "{resolution:?}: {stats:?}",
        );
        assert!(world.host.any_quarantined().is_empty());
        assert!(set.reservation(stream).is_none(), "expired reservation was settled first");
        assert_eq!(world.acts().len(), 1, "{resolution:?} must not replay the held action");
        let snapshot = world.host.bus().snapshot(0);
        let quarantine = snapshot
            .iter()
            .filter(|event| event.kind == EventKind::Other("tool.quarantined".to_owned()))
            .collect::<Vec<_>>();
        let decisions = snapshot
            .iter()
            .filter(|event| event.kind == EventKind::Other("tool.quarantine_resolved".to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(quarantine.len(), 1, "{resolution:?}: expiry transition is not swallowed");
        assert_eq!(decisions.len(), 1);
        assert_eq!(quarantine[0].data["quarantine_reason"], json!("no_device_report"));
        assert_eq!(quarantine[0].data["since_us"], json!(expires));
        assert_eq!(decisions[0].data["actor"], json!(actor));
        assert_eq!(decisions[0].data["quarantine_reason"], json!("no_device_report"));
        assert_eq!(decisions[0].data["since_us"], json!(expires));
        assert_eq!(decisions[0].data["member_object"], json!(reservation.member.object));
        assert_eq!(decisions[0].data["task_id"], json!(task.id));
        let expected_resolution = match resolution {
            Resolution::Released => "released",
            Resolution::Consumed => "consumed",
        };
        assert_eq!(decisions[0].data["resolution"], json!(expected_resolution));
        world.host.kernel_mut().fail(turn);
    }
}


#[test]
fn any_confirm_at_exact_expiry_reports_timeout_quarantine_then_refuses_quarantined() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let operator = world
        .host
        .authorize_any_task_operator("operator-confirm-race")
        .expect("operator capability");
    let turn = world.turn();
    let now = world.clock.now();
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"confirm-race","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the any tool round starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the started action is held without a device report",
    );
    let task = lifecycle_task("confirm-race");
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the held tool round has its kernel stream");
    let expires = set.reservation(stream).expect("the live reservation is recorded").expires_us;
    assert!(world.clock.now() < expires);
    world.clock.set(expires);
    assert_eq!(
        world.host.any_task_confirm(&operator, task, expires),
        Err(AnyTaskRefusal::Quarantined),
        "the due lease becomes quarantined before confirmation is considered",
    );
    let quarantined = lifecycle_events(&world, "tool.quarantined");
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0]["quarantine_reason"], json!("no_device_report"));
    assert_eq!(quarantined[0]["since_us"], json!(expires));
    assert!(
        lifecycle_events(&world, "tool.task_confirmed").is_empty(),
        "the refused confirmation must not emit a success decision",
    );
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 1, 0), "{stats:?}");
    assert_eq!(world.host.any_task_quarantined(task).len(), 1);
    assert!(set.reservation(stream).is_none());
    assert_eq!(world.acts().len(), 1, "refused confirmation never replays the action");
    assert!(
        world.host.next_wake_us().is_none_or(|at| at > expires),
        "the timed-out lease now waits for an operator, with no overdue wake",
    );
    world.host.kernel_mut().fail(turn);
}
#[test]
fn any_resolve_released_after_ttl_reclaims_idle_consumed_stats_and_wake_immediately() {
    let mut world = World::new();
    world.candidates();
    world.device.script([
        hyperreactor_kernel::host::testing::ActScript::applied(),
        hyperreactor_kernel::host::testing::ActScript::uncertain("second member outcome unknown"),
    ]);
    selector_send(&mut world, json!({"task":"resolve-ttl","count":1}));
    selector_send(&mut world, json!({"task":"resolve-ttl","count":1}));
    assert_eq!(world.acts().len(), 2, "Go was consumed, Stop was attempted and is uncertain");
    let task = lifecycle_task("resolve-ttl");
    let stats = world.host.any_task_stats(task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (1, 1, 0), "{stats:?}");
    let anchored = stats.last_active_us.expect("the key remembers its last activity");
    let due = anchored + 60_000_001;
    let operator = world
        .host
        .authorize_any_task_operator("operator-ttl")
        .expect("operator capability");
    let member = world.host.any_task_quarantined(task)[0].id;
    world.clock.set(due);
    world.host.step(due);
    let pinned = world.host.any_task_stats(task);
    assert_eq!(
        (pinned.consumed, pinned.quarantined, pinned.held),
        (1, 1, 0),
        "a quarantined member pins the idle consumed set even after its TTL",
    );
    assert_eq!(pinned.last_active_us, Some(anchored));
    let announced = lifecycle_events(&world, "tool.quarantined").len();
    assert_eq!(announced, 1);
    // Consecutive host passes that still see the same resident quarantine do
    // not re-announce or rescan it; unrelated timers accumulate no repeat work.
    for _ in 0..8 {
        world.host.step(due);
    }
    assert_eq!(lifecycle_events(&world, "tool.quarantined").len(), announced);
    let repeated = world.host.any_task_stats(task);
    assert_eq!((repeated.consumed, repeated.quarantined, repeated.held), (1, 1, 0), "{repeated:?}");
    assert!(
        world.host.next_wake_us().is_none_or(|at| at > due),
        "a quarantine-pinned idle key offers no recycled-TTL wake",
    );
    let resolved = world
        .host
        .any_task_resolve_quarantine(&operator, task, member, Resolution::Released, due);
    assert_eq!(
        resolved,
        Ok(AnyTaskDecision::QuarantineResolved { resolution: Resolution::Released }),
    );
    let after = world.host.any_task_stats(task);
    assert_eq!(
        (after.consumed, after.quarantined, after.held),
        (0, 0, 0),
        "releasing the last undecided member re-applies a now-due idle TTL: {after:?}",
    );
    assert_eq!(after.last_active_us, None, "the empty key is reaped in the same call");
    assert!(
        world.host.next_wake_us().is_none_or(|at| at > due),
        "the due consumed-TTL wake is withdrawn immediately after resolution",
    );
    assert_eq!(world.acts().len(), 2, "resolution never replays the quarantined attempt");
}

#[test]
fn any_real_epoch_change_seals_old_scene_and_sweeps_its_lease_stale_while_source_is_none() {
    let mut world = World::new();
    world.candidates();
    world
        .device
        .script([hyperreactor_kernel::host::testing::ActScript::uncertain(
            "the old-scene quarantine exists before the switch",
        )]);
    selector_send(&mut world, json!({"task":"old-quarantine","count":1}));
    let old_quarantine_task = lifecycle_task("old-quarantine");
    assert_eq!(world.host.any_task_stats(old_quarantine_task).quarantined, 1);
    let quarantine_events_before = lifecycle_events(&world, "tool.quarantined").len();
    assert_eq!(quarantine_events_before, 1);

    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"old-lease","count":1,"selector":{"ids":[2]}}),
            now + 1,
        )
        .expect("the old-scene lease starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the old-scene action is held without a device report",
    );
    let lease_task = lifecycle_task("old-lease");
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the old-scene round has its stream");
    let reservation = set.reservation(stream).expect("old-scene lease is recorded");
    assert_eq!(
        reservation.state,
        hyperreactor_kernel::targets::ReservationState::Started,
    );
    let expires = reservation.expires_us;
    assert_eq!(world.host.any_task_stats(lease_task).held, 1);

    // A real adapter event advances the epoch while the new listing has not
    // arrived yet: the production candidate source is None for the whole gap.
    world
        .device
        .push(hyperreactor_kernel::adapter::DeviceMessage::Event(
            hyperreactor_kernel::adapter::Event {
                kind: hyperreactor_kernel::adapter::EventKind::Scene,
                epoch: Some(2),
                revision: Some(2),
                data: json!({
                    "type": "event",
                    "kind": "scene",
                    "epoch": 2,
                    "revision": 2,
                    "url": "https://example.com/app",
                    "title": "Recording",
                    "foreground": true,
                    "visible": true,
                    "viewport": {"w": 800, "h": 600, "dpr": 1.0},
                }),
            },
        ));
    assert!(
        pump_until(&mut world, |world| {
            world.host.scene().epoch == 2 && world.host.tools().candidates().is_none()
        }),
        "the host observed the epoch change and withdrew the old listing without a replacement",
    );
    assert!(world.clock.now() < expires, "scene switch must precede lease expiry");
    assert_eq!(
        world.host.any_task_stats(old_quarantine_task).quarantined,
        0,
        "old-scene quarantine is cleared as soon as the host knows the epoch changed",
    );
    let old_stats = world.host.any_task_stats(old_quarantine_task);
    assert_eq!((old_stats.consumed, old_stats.quarantined, old_stats.held), (0, 0, 0));
    let lease_stats = world.host.any_task_stats(lease_task);
    assert_eq!((lease_stats.consumed, lease_stats.quarantined, lease_stats.held), (0, 0, 0));
    assert!(world.host.any_quarantined().is_empty());
    assert!(
        set.reservation(stream).is_some(),
        "the old-scene lease stays recorded until its timeout or receipt",
    );
    assert_eq!(world.acts().len(), 2, "old quarantine and held action only");

    let delta = expires.saturating_sub(world.clock.now());
    let late = world.clock.advance(delta);
    assert_eq!(late, expires);
    world.host.step(late);
    assert!(
        set.reservation(stream).is_none(),
        "the host pass swept the expired old-scene lease",
    );
    let after = world.host.any_task_stats(lease_task);
    assert_eq!((after.consumed, after.quarantined, after.held), (0, 0, 0), "{after:?}");
    assert!(world.host.any_quarantined().is_empty());
    assert_eq!(
        lifecycle_events(&world, "tool.quarantined").len(),
        quarantine_events_before,
        "old-scene timeout with source=None must be stale, never a new quarantine",
    );
    assert_eq!(world.acts().len(), 2, "sweeping the stale lease never retries or replays it");
    assert!(
        world.host.next_wake_us().is_none_or(|at| at > late),
        "the swept stale lease leaves no overdue wake",
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn any_new_scene_observation_before_old_lease_expiry_still_sweeps_the_old_lease_stale() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let (old_round, _old_reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"old-before-new","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the old-scene lease starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the old-scene action is held",
    );
    let old_task = lifecycle_task("old-before-new");
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let old_stream = world
        .host
        .rounds()
        .get(old_round)
        .and_then(|state| state.stream)
        .expect("the old-scene round has its stream");
    let old_reservation = set.reservation(old_stream).expect("old-scene lease is recorded");
    let old_expires = old_reservation.expires_us;
    assert!(world.clock.now() < old_expires);
    assert_eq!(world.host.any_task_stats(old_task).held, 1);

    world
        .device
        .push(hyperreactor_kernel::adapter::DeviceMessage::Event(
            hyperreactor_kernel::adapter::Event {
                kind: hyperreactor_kernel::adapter::EventKind::Scene,
                epoch: Some(2),
                revision: Some(2),
                data: json!({
                    "type": "event",
                    "kind": "scene",
                    "epoch": 2,
                    "revision": 2,
                    "url": "https://example.com/app",
                    "title": "Recording",
                    "foreground": true,
                    "visible": true,
                    "viewport": {"w": 800, "h": 600, "dpr": 1.0},
                }),
            },
        ));
    assert!(
        pump_until(&mut world, |world| {
            world.host.scene().epoch == 2 && world.host.tools().candidates().is_none()
        }),
        "the epoch switch happened before a fresh listing arrives",
    );
    assert!(world.clock.now() < old_expires);
    let new_items = vec![roi_candidate(1, 100, 100, 40, 20), roi_candidate(2, 300, 200, 40, 20)];
    world.host.tools_mut().set_candidates(
        &new_items,
        Scene { namespace: 0, epoch: 2 },
        world.clock.now(),
        1.0,
    );
    world.step();
    assert!(world.clock.now() < old_expires, "new listing accepted before old lease expiry");
    let snapshot = set.snapshot().expect("the new scene listing was accepted on refresh");
    assert_eq!(snapshot.scene, Scene { namespace: 0, epoch: 2 });
    assert_eq!(
        world.host.any_task_stats(old_task).held,
        0,
        "the old scene ledger was not inherited by the new scene",
    );
    assert_eq!(set.reservation(old_stream).map(|r| r.expires_us), Some(old_expires));
    assert!(world.host.any_quarantined().is_empty());

    // A new explicit task in the new scene is independent of the old lease,
    // even on the same member identity. The old scene lease remains recorded.
    // The original caller turn is still active and the default External caller
    // admits only one in-flight round, so this concurrent task uses a second
    // legitimately registered External caller rather than exceeding that gate.
    let second_caller = register_external_model(
        &mut world.host,
        1,
        "caller-new-scene",
        world.clock.now(),
    );
    let new_turn = turn_for(&mut world, second_caller, "caller-new-scene");
    let new_now = world.clock.now();
    let (new_round, _new_reply) = world
        .host
        .signal_tool(
            "any",
            &new_turn,
            json!({"task":"new-scene-task","count":1,"selector":{"ids":[1]}}),
            new_now + 1,
        )
        .expect("the new-scene task starts despite the old lease");
    let new_task = lifecycle_task("new-scene-task");
    // The second caller legally opens a second any round, but the kernel's
    // Claim::Click is global: the old Started click still owns it while the
    // recording device holds its ticket. The new click must queue, not create
    // a second held ticket. Wait for both rounds to exist, then assert that
    // serialization instead of inventing concurrent physical clicks.
    assert!(
        pump_until(&mut world, |world| world.host.rounds().len() >= 2),
        "the second caller's any round is admitted while its click waits for Click claim",
    );
    assert_eq!(world.acts().len(), 1, "the queued new-scene click has not reached the device");
    assert_eq!(world.device.held_tickets().len(), 1, "only the old click is held by the device");
    assert!(world.clock.now() < old_expires, "the new round opened before the old lease deadline");

    // Let the old lease expire while its device click is still held. The
    // stale ledger timeout is independent from the kernel Click claim: the old
    // reservation is discarded, but the device claim remains until its receipt.
    let delta = old_expires.saturating_sub(world.clock.now());
    let late = world.clock.advance(delta);
    assert_eq!(late, old_expires);
    world.host.step(late);
    assert!(
        set.reservation(old_stream).is_none(),
        "the old-scene reservation expired and was swept stale after the new observation",
    );
    let after_old = world.host.any_task_stats(old_task);
    assert_eq!((after_old.consumed, after_old.quarantined, after_old.held), (0, 0, 0), "{after_old:?}");
    assert!(world.host.any_quarantined().is_empty());
    assert!(
        lifecycle_events(&world, "tool.quarantined").is_empty(),
        "the old-scene stale timeout must not be announced as quarantine",
    );
    assert_eq!(world.acts().len(), 1, "the stale timeout does not retry or replay the old click");
    assert_eq!(world.device.held_tickets().len(), 1, "the old device claim is still outstanding");

    // Refresh the same epoch2 observation at its current capture time. The new
    // round has been waiting almost a full lease TTL behind the old claim; a
    // fresh listing keeps its eventual prediction inside max_age. This is a
    // same-scene refresh only (no new transition, no task reset).
    let refreshed_items = vec![roi_candidate(1, 100, 100, 40, 20), roi_candidate(2, 300, 200, 40, 20)];
    world.host.tools_mut().set_candidates(
        &refreshed_items,
        Scene { namespace: 0, epoch: 2 },
        old_expires,
        1.0,
    );

    // Completing the old click now releases the kernel Click claim. Its late
    // receipt settles against a reservation already removed as Stale (reported
    // as unsettled, never quarantined), and only then may the queued new-scene
    // click reach the device and establish its own live reservation.
    world.device.start_acts();
    assert!(
        pump_until(&mut world, |world| {
            world.acts().len() == 2 && world.device.held_tickets().len() == 1
        }),
        "after the old device receipt releases Click, the queued new-scene click reaches the device",
    );
    let new_stats = world.host.any_task_stats(new_task);
    assert_eq!((new_stats.consumed, new_stats.quarantined, new_stats.held), (0, 0, 1), "{new_stats:?}");
    let new_stream = world
        .host
        .rounds()
        .get(new_round)
        .and_then(|state| state.stream)
        .expect("the queued new-scene round has its stream once dispatched");
    let new_reservation = set.reservation(new_stream).expect("new-scene lease is recorded once dispatched");
    assert_eq!(new_reservation.scene, Scene { namespace: 0, epoch: 2 });
    assert_eq!(
        new_reservation.state,
        hyperreactor_kernel::targets::ReservationState::Started,
    );
    let new_expires = new_reservation.expires_us;
    assert!(new_expires > old_expires, "the new lease is still live at the old deadline");
    assert!(
        set.reservation(old_stream).is_none(),
        "the old reservation stays gone after its late device receipt",
    );
    assert_eq!(world.host.any_task_stats(new_task).held, 1);
    let old_after_late = world.host.any_task_stats(old_task);
    assert_eq!(
        (old_after_late.consumed, old_after_late.quarantined, old_after_late.held),
        (0, 0, 0),
        "the old stale lease is not revived or quarantined by its late receipt: {old_after_late:?}",
    );
    assert!(world.host.any_quarantined().is_empty());
    assert!(
        lifecycle_events(&world, "tool.quarantined").is_empty(),
        "neither the stale timeout nor its late receipt announces quarantine",
    );
    let unsettled: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("tool.receipt_unsettled".to_owned()))
        .collect();
    assert_eq!(unsettled.len(), 1, "the old late receipt is reported as unsettled, not settled");
    assert_eq!(unsettled[0].data["disposition"], json!("Unknown"));
    assert_eq!(world.acts().len(), 2, "one old click plus one new-scene click, with no replay");
    world.host.kernel_mut().fail(new_turn);
    world.host.kernel_mut().fail(turn);
}

#[test]
fn any_direct_scene_injection_expiry_does_not_announce_quarantine_discarded_by_same_refresh() {
    let mut world = World::new();
    world.candidates();
    world.device.hold_acts(true);
    let turn = world.turn();
    let now = world.clock.now();
    let (round, _reply) = world
        .host
        .signal_tool(
            "any",
            &turn,
            json!({"task":"injected-scene-old","count":1,"selector":{"ids":[1]}}),
            now + 1,
        )
        .expect("the old direct-injection scene lease starts");
    assert!(
        pump_until(&mut world, |world| world.device.held_tickets().len() == 1),
        "the old direct-injection lease reaches the device and is held as Started",
    );
    let old_task = lifecycle_task("injected-scene-old");
    let region = world.host.scene().viewport_roi().expect("a viewport");
    let age = world.host.candidate_max_age_us();
    let set = world.host.tools_mut().any_set(region, age);
    let stream = world
        .host
        .rounds()
        .get(round)
        .and_then(|state| state.stream)
        .expect("the old-scene round has its stream");
    let expires = set.reservation(stream).expect("old lease is recorded").expires_us;
    assert!(world.clock.now() < expires);
    assert_eq!(world.host.any_task_stats(old_task).held, 1);

    // Public compatibility injection changes the snapshot to a new Scene
    // without the real BridgeEvent path that seals the ledger. No Host pass
    // or operator call has observed the old lease expiry yet.
    world.clock.set(expires);
    let fresh = vec![roi_candidate(1, 100, 100, 40, 20), roi_candidate(2, 300, 200, 40, 20)];
    world.host.tools_mut().set_candidates(
        &fresh,
        Scene { namespace: 0, epoch: 2 },
        expires,
        1.0,
    );
    assert_eq!(world.host.scene().epoch, 1, "direct injection does not update Host scene state");

    // One Host pass refreshes: old lease expiry (epoch1) queues a timeout
    // quarantine, then the same refresh accepts epoch2 and clears old tasks.
    // The cleared entry must not be announced after the new snapshot is live.
    world.host.step(expires);
    let snapshot = set.snapshot().expect("new injected observation is live after the refresh");
    assert_eq!(snapshot.scene, Scene { namespace: 0, epoch: 2 });
    assert!(set.reservation(stream).is_none(), "the old-scene lease expired in this refresh");
    let stats = world.host.any_task_stats(old_task);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0), "{stats:?}");
    assert!(world.host.any_quarantined().is_empty(), "the discarded old quarantine is not queryable");
    let announced = lifecycle_events(&world, "tool.quarantined");
    assert!(
        announced.is_empty(),
        "a quarantine discarded by the same refresh must not be broadcast: {announced:?}",
    );
    assert_eq!(world.acts().len(), 1, "the old-scene work is neither retried nor replayed");
    assert!(
        world.host.next_wake_us().is_none_or(|at| at > expires),
        "the discarded old-scene quarantine leaves no wake or stale deadline",
    );
    world.host.kernel_mut().fail(turn);
}

#[test]
fn tool_slots_and_enabled_flags_match_the_documented_contract() {
    use hyperreactor_kernel::host::config::{ConfigError, HostConfig};

    let errors_for = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("the configuration must be refused: {text}"),
        Err(errors) => errors,
    };

    // Omitted tools and kernel sections keep the documented defaults: the
    // two tool Triggers are enabled and take the last two of 16 slots.
    let (defaults, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .expect("an omitted tools section uses the documented defaults");
    assert!(defaults.tools.enabled);
    assert_eq!(defaults.tools.any_slot, None);
    assert_eq!(defaults.tools.track_slot, None);
    assert_eq!(defaults.concurrency.slots, 16);
    assert_eq!(defaults.tool_slots(), Some((14, 15)));

    // Explicit tool slots are accepted when distinct and inside the kernel.
    let (explicit, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":4},"tools":{"any_slot":0,"track_slot":3}}"#,
        0,
    )
    .expect("distinct in-range tool slots are accepted");
    assert_eq!(explicit.tool_slots(), Some((0, 3)));

    // Three slots are the minimum for the two tool Triggers plus one caller.
    let (three, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":3}}"#,
        0,
    )
    .expect("three slots with tools enabled are accepted");
    assert_eq!(three.tool_slots(), Some((1, 2)));

    // Disabling tools removes the need for their slots.
    let (disabled, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":2},"tools":{"enabled":false}}"#,
        0,
    )
    .expect("two slots are accepted when tools are disabled");
    assert_eq!(disabled.tool_slots(), None);

    // With tools enabled, fewer than three slots are refused with the exact
    // configuration error.
    let errors = errors_for(r#"{"device":{"url":"about:blank"},"kernel":{"slots":2}}"#);
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.enabled",
            "the two tool Triggers need at least 3 slots, the kernel has 2"
        )]
    );

    // Each explicit tool slot must be inside the kernel slot count.
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":4},"tools":{"any_slot":4}}"#,
    );
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.any_slot",
            "slot 4 is outside the 4 slots"
        )]
    );
    let errors = errors_for(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":4},"tools":{"track_slot":4}}"#,
    );
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.track_slot",
            "slot 4 is outside the 4 slots"
        )]
    );

    // The two tool Triggers cannot share one slot.
    let errors =
        errors_for(r#"{"device":{"url":"about:blank"},"tools":{"any_slot":1,"track_slot":1}}"#);
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.track_slot",
            "both tool Triggers ask for slot 1"
        )]
    );

    // The reserved slots belong to the tool Triggers while tools are enabled.
    // The kernel Program `capture` entry needs only the view right.
    let capture = r#"{
        "source": {"kind": "once", "at_ms": 0},
        "limits": {"max_fires": 1},
        "target": {"kind": "program", "program": {"id": 18446744073709551615, "function": "capture"}},
        "rights": ["fire", "renew", "commit", "run", "view"]
    }"#;
    let capture = capture.trim_start_matches('{').trim_end_matches('}');
    let reserved = format!(
        r#"{{"device":{{"url":"about:blank"}},"kernel":{{"slots":4}},"triggers":[{{"slot":2,{capture}}}]}}"#
    );
    let errors = errors_for(&reserved);
    assert_eq!(
        errors,
        [ConfigError::new(
            "triggers[0].slot",
            "slot 2 is taken by a tool Trigger"
        )]
    );
    // With tools disabled the same slot belongs to the ordinary Trigger pool.
    let freed = format!(
        r#"{{"device":{{"url":"about:blank"}},"kernel":{{"slots":4}},"tools":{{"enabled":false}},"triggers":[{{"slot":2,{capture}}}]}}"#
    );
    let (_, resolved) =
        HostConfig::check(&freed, 0).expect("slot 2 is free when the tool Triggers are disabled");
    assert_eq!(resolved.triggers[0].slot, 2);
}

#[test]
fn tool_feed_and_vision_configuration_validation_matches_the_documented_contract() {
    use hyperreactor_kernel::host::config::{ConfigError, HostConfig};

    let check_tools = |tools: serde_json::Value| {
        HostConfig::check(
            &json!({"device": {"url": "about:blank"}, "tools": tools}).to_string(),
            0,
        )
    };
    let errors_for = |tools: serde_json::Value| {
        let text = tools.to_string();
        match check_tools(tools) {
            Ok(_) => panic!("tools configuration must be refused: {text}"),
            Err(errors) => errors,
        }
    };

    // Omitted feed and vision sections keep the documented defaults.
    let (defaults, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .expect("an omitted tools section uses the documented defaults");
    let candidates = defaults.tools.candidates;
    assert!(!candidates.enabled);
    assert_eq!(candidates.refresh_ms, 250);
    assert_eq!(candidates.max_age_ms, 2_000);
    assert_eq!(candidates.timeout_ms, 1_000);
    assert_eq!(candidates.roi, None);
    let vision = &defaults.tools.vision;
    assert!(!vision.enabled);
    assert_eq!(vision.refresh_ms, 100);
    assert_eq!(vision.timeout_ms, 1_000);
    assert_eq!(vision.max_age_ms, 800);
    assert_eq!(vision.roi, None);
    assert!(vision.tracks.is_empty());

    // Both production feeds need the tool Triggers they authorize.
    let errors = errors_for(json!({"enabled": false, "candidates": {"enabled": true}}));
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.candidates.enabled",
            "the candidate feed needs tools.enabled: the tool Triggers authorize it"
        )]
    );
    let errors = errors_for(json!({"enabled": false, "vision": {"enabled": true}}));
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.vision.enabled",
            "the adapter view producer needs tools.enabled: the track tool Trigger authorizes it"
        )]
    );

    // Candidate feed timing bounds: the timeout must exceed the refresh.
    let errors = errors_for(json!({"candidates": {"enabled": true, "refresh_ms": 0}}));
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.candidates.refresh_ms",
            "the refresh interval must be at least 1 ms"
        )]
    );
    let errors = errors_for(json!({"candidates": {"enabled": true, "max_age_ms": 0}}));
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.candidates.max_age_ms",
            "a candidate snapshot must have a positive maximum age"
        )]
    );
    for timeout_ms in [0u64, 250] {
        let errors = errors_for(json!({
            "candidates": {"enabled": true, "refresh_ms": 250, "timeout_ms": timeout_ms}
        }));
        assert_eq!(
            errors,
            [ConfigError::new(
                "tools.candidates.timeout_ms",
                "the request timeout must be greater than the refresh interval"
            )],
            "timeout_ms={timeout_ms}"
        );
    }
    let (candidate_ok, _) = check_tools(json!({
        "candidates": {
            "enabled": true,
            "refresh_ms": 250,
            "max_age_ms": 500,
            "timeout_ms": 251
        }
    }))
    .expect("251 ms exceeds the 250 ms refresh");
    assert_eq!(candidate_ok.tools.candidates.timeout_ms, 251);
    assert_eq!(candidate_ok.tools.candidates.max_age_ms, 500);

    // Vision timing checks report one tools.vision error.
    for vision in [
        json!({"enabled": true, "refresh_ms": 0}),
        json!({"enabled": true, "max_age_ms": 0}),
        json!({"enabled": true, "refresh_ms": 100, "timeout_ms": 100}),
    ] {
        let errors = errors_for(json!({"vision": vision}));
        assert_eq!(
            errors,
            [ConfigError::new(
                "tools.vision",
                "refresh_ms and max_age_ms must be positive and timeout_ms greater than refresh_ms"
            )],
            "vision={vision}"
        );
    }

    // A track needs a unique non-blank name without control characters, a
    // candidate label and an odd icon patch in 5..=63; its speed and error
    // bound must be positive and its gap at least vision.max_age_ms.
    let (track_defaults, _) = check_tools(json!({
        "vision": {"enabled": true, "tracks": [{"name": "go", "label": "Go"}]}
    }))
    .expect("a minimal track is accepted and uses the documented defaults");
    let track = &track_defaults.tools.vision.tracks[0];
    assert_eq!(track.icon_px, 21);
    assert_eq!(track.speed_px_s, 1_200);
    assert_eq!(track.max_gap_us, 1_000_000);
    assert_eq!(track.max_error_px, 48);

    let name_rule =
        "a track needs a non-blank, unique name without control characters and at most 8192 bytes";
    for name in ["", "   ", "bad\u{1}name"] {
        let errors = errors_for(json!({
            "vision": {"enabled": true, "tracks": [{"name": name, "label": "Go"}]}
        }));
        assert_eq!(
            errors,
            [ConfigError::new("tools.vision.tracks[0]", name_rule)],
            "name={name:?}"
        );
    }
    let long_name = "a".repeat(8193);
    let errors = errors_for(json!({
        "vision": {"enabled": true, "tracks": [{"name": long_name, "label": "Go"}]}
    }));
    assert_eq!(
        errors,
        [ConfigError::new("tools.vision.tracks[0]", name_rule)]
    );
    let (max_name, _) = check_tools(json!({
        "vision": {"enabled": true, "tracks": [{"name": "a".repeat(8192), "label": "Go"}]}
    }))
    .expect("an 8192-byte track name is at the inclusive limit");
    assert_eq!(max_name.tools.vision.tracks[0].name.len(), 8192);
    let errors = errors_for(json!({
        "vision": {
            "enabled": true,
            "tracks": [
                {"name": "go", "label": "Go"},
                {"name": "go", "label": "Go"}
            ]
        }
    }));
    assert_eq!(
        errors,
        [ConfigError::new("tools.vision.tracks[1]", name_rule)]
    );
    let errors = errors_for(json!({
        "vision": {"enabled": true, "tracks": [{"name": "go", "label": ""}]}
    }));
    assert_eq!(
        errors,
        [ConfigError::new(
            "tools.vision.tracks[0]",
            "a track needs a candidate label"
        )]
    );
    for icon_px in [3u32, 20, 65] {
        let errors = errors_for(json!({
            "vision": {"enabled": true, "tracks": [{"name": "go", "label": "Go", "icon_px": icon_px}]}
        }));
        assert_eq!(
            errors,
            [ConfigError::new(
                "tools.vision.tracks[0]",
                "icon_px must be odd and in 5..=63"
            )],
            "icon_px={icon_px}"
        );
    }
    for icon_px in [5u32, 63] {
        let (_, _) = check_tools(json!({
            "vision": {"enabled": true, "tracks": [{"name": "go", "label": "Go", "icon_px": icon_px}]}
        }))
        .unwrap_or_else(|errors| panic!("icon_px={icon_px} should be accepted: {errors:?}"));
    }
    let motion_rule =
        "speed_px_s and max_error_px must be positive and max_gap_us at least max_age_ms";
    for track in [
        json!({"name": "go", "label": "Go", "speed_px_s": 0}),
        json!({"name": "go", "label": "Go", "max_error_px": 0}),
        json!({"name": "go", "label": "Go", "max_gap_us": 799_999}),
    ] {
        let errors = errors_for(json!({
            "vision": {"enabled": true, "tracks": [track]}
        }));
        assert_eq!(
            errors,
            [ConfigError::new("tools.vision.tracks[0]", motion_rule)],
            "track={track}"
        );
    }
    let (_, _) = check_tools(json!({
        "vision": {
            "enabled": true,
            "tracks": [{"name": "go", "label": "Go", "max_gap_us": 800_000}]
        }
    }))
    .expect("max_gap_us equal to vision.max_age_ms in microseconds is accepted");
}
