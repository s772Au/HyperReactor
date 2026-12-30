include!("support/w2_menu.rs");

use hyperreactor_kernel::{
    adapter::{ActOp, Candidate},
    contract::{
        Status,
        config::{
            ProgramRef, RpmClass, SignalSpec, TargetConfig,
        },
        perm::Verb,
    },
    entries::Access,
    host::{
        program::{
            Body, EntrySpec, HostFn, HostResult, ProgramRegistry, ProgramSpec,
        },
        testing::scene,
    },
    programs,
    roi::Roi,
    targets::Scene,
    tracking::{Method, Policy as TrackPolicy, Tracker},
    vision::Icon,
};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
};

fn registry_with_counter(counter: Arc<AtomicUsize>) -> ProgramRegistry {
    let body: HostFn = Arc::new(move |_host, call| {
        counter.fetch_add(1, Ordering::SeqCst);
        HostResult::Done {
            turn: call.turn,
            reply: Some(json!({"answer": 42})),
        }
    });
    let spec = ProgramSpec::new(
        17,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        },
    )
    .entry(EntrySpec {
        name: "predict".into(),
        access: Access::Concurrent(2.try_into().unwrap()),
        default: programs::Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Host(body),
    });
    let mut registry = ProgramRegistry::new();
    assert!(registry.install(spec));
    registry
}

fn program_target(channel: &str, signal_name: Option<&str>) -> TriggerConfig {
    let mut c = model_config(
        hyperreactor_kernel::contract::config::Ring::Reactor,
        &[],
        false,
        RenewMode::Auto,
    );
    c.source.kind = if signal_name.is_some() {
        SourceKind::Signal
    } else {
        SourceKind::External
    };
    c.source.signal = signal_name.map(|name| SignalSpec { name: name.into() });
    c.source.external = signal_name.is_none().then(|| ExternalSpec { channel: channel.into() });
    c.target = TargetConfig {
        kind: TargetKind::Program,
        program: Some(ProgramRef {
            id: 17,
            version: None,
            function: "predict".into(),
        }),
        policy: hyperreactor_kernel::contract::config::Policy::Ordered,
        exclusive_instance: false,
        r#macro: None,
    };
    c.limits.budget.rpm_class = RpmClass::Shared;
    c
}

#[test]
fn w2_5_tg_text_wait_end_renew_execute_and_refuse_per_ring() {
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        // tg '+' succeeds with the renew permission.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "tg", r#"{"cmd":"+"}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
        assert_eq!(rig.refused(), 0, "tg + authorized ({ring:?})");
        assert_eq!(rig.host.kernel().state(rig.caller).unwrap().status(), Status::Running);
        // tg without RENEW is refused.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "tg", r#"{"cmd":"+"}"#), completed()]],
            Default::default(),
        );
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::RENEW, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.refused() >= 1, "tg + refused without RENEW ({ring:?})");

        // text with free_text allowed, refused when disabled.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "text", r#"{"text":"hello"}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(rig.refused(), 0, "text authorized ({ring:?})");
        assert_eq!(rig.round_committed(), 1, "text committed ({ring:?}) events {:?}", rig.host.bus().snapshot(0).iter().map(|e| e.kind.as_str()).collect::<Vec<_>>());
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            false,
            vec![vec![call("c1", "text", r#"{"text":"hello"}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.refused() >= 1, "text refused when free_text false ({ring:?})");

        // wait barrier lets the following click execute; a malformed wait is
        // rejected before any effect.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "wait", r#"{"ms":10}"#),
                call("c2", "click", r#"{"x":10,"y":20}"#),
                completed(),
            ]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| !r.device.acts().is_empty() && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(rig.device.acts().len(), 1, "wait allowed following click ({ring:?})");
        assert_eq!(rig.refused(), 0);
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "wait", r#"{"ms":0}"#),
                call("c2", "click", r#"{"x":10,"y":20}"#),
                completed(),
            ]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.device.acts().is_empty(), "malformed wait must run nothing ({ring:?})");
        let aborted = rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted).count();
        assert!(aborted >= 1, "malformed wait aborted the round ({ring:?})");

        // end closes the round; malformed end is rejected.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "end", r#"{}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(rig.refused(), 0, "end authorized ({ring:?})");
        assert_eq!(rig.round_committed(), 1);
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "end", r#"{"x":1}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        let aborted = rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted).count();
        assert!(aborted >= 1, "malformed end aborted the round ({ring:?})");

        // renew keeps an explicit-mode Trigger running; without the RENEW bit
        // the same renewal does not keep it alive.
        let explicit = |ring: Ring, revoke: bool| {
            let mut config = HostConfig::default();
            config.concurrency.slots = 8;
            config.tools.enabled = true;
            config.security.policy = test_policy();
            let device = Arc::new(RecordingDevice::default());
            let output = Arc::new(RecordingOutput::new());
            let transport = Arc::new(ScriptedTransport::new(vec![vec![
                call("c1", "renew", r#"{}"#),
                completed(),
            ]]));
            let mut host = Host::new(
                config,
                HostDeps {
                    device: device.clone(),
                    output: output.clone(),
                    model: Some(transport.clone()),
                    bus: EventBus::default(),
                    programs: Default::default(),
                    runners: Vec::new(),
                    clock: Arc::new(ManualClock::new(NOW)),
                },
            );
            let mut now = NOW;
            for _ in 0..2000 {
                if host.scene().observed {
                    break;
                }
                host.step(now);
                now += 1_000;
                std::thread::sleep(Duration::from_micros(200));
            }
            let cring = match ring {
                Ring::System => hyperreactor_kernel::contract::config::Ring::System,
                Ring::Supervisor => hyperreactor_kernel::contract::config::Ring::Supervisor,
                Ring::Reactor => hyperreactor_kernel::contract::config::Ring::Reactor,
            };
            let caller = host
                .register(
                    0,
                    ring,
                    Rights::ALL,
                    Arc::new(model_config(cring, ALL_TAIL, true, RenewMode::Explicit)),
                    now,
                )
                .unwrap();
            let mut rig = Rig {
                host,
                device,
                output,
                transport,
                caller,
                now,
            };
            if revoke {
                assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::RENEW, |_, _, _| true));
            }
            rig.fire_and_settle();
            rig
        };
        let mut rig = explicit(ring, false);
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(rig.refused(), 0, "renew authorized ({ring:?})");
        assert_eq!(rig.host.kernel().state(rig.caller).unwrap().status(), Status::Running);
        let mut rig = explicit(ring, true);
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_ne!(
            rig.host.kernel().state(rig.caller).map(|s| s.status()),
            Some(Status::Running),
            "renewal without RENEW must not keep the instance running ({ring:?})"
        );
    }
}

#[test]
fn w2_5_signal_call_program_reply_execute_and_refuse_per_ring() {
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        // signal -> a named signal subscriber runs its own model round.
        let signal_callee = || {
            let mut c = model_config(
                hyperreactor_kernel::contract::config::Ring::Reactor,
                &[],
                false,
                RenewMode::Auto,
            );
            c.source.kind = SourceKind::Signal;
            c.source.external = None;
            c.source.signal = Some(SignalSpec { name: "ping".into() });
            c.input.blocks[0].text = "signalled".into();
            c
        };
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![
                vec![call("c1", "signal", r#"{"to":"ping"}"#), completed()],
                vec![completed()],
            ],
            Default::default(),
        );
        rig.host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(signal_callee()), rig.now)
            .expect("signal subscriber");
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| r.transport.requests().len() >= 2 && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(ok && rig.transport.requests().len() == 2, "signal run ({ring:?}) requests={} events={:?}", rig.transport.requests().len(), rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
        assert_eq!(rig.refused(), 0, "signal authorized ({ring:?})");
        assert!(rig.round_committed() >= 2, "the signal subscriber round committed ({ring:?})");
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![
                vec![call("c1", "signal", r#"{"to":"ping"}"#), completed()],
                vec![completed()],
            ],
            Default::default(),
        );
        rig.host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(signal_callee()), rig.now)
            .unwrap();
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::SIGNAL, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(rig.transport.requests().len(), 1, "denied signal delivered no subscriber round ({ring:?})");
        assert!(rig.refused() >= 1, "denied signal refused ({ring:?})");
        let refusal = rig
            .host
            .bus()
            .snapshot(0)
            .into_iter()
            .rev()
            .find(|event| event.kind == EventKind::Other("intent.refused".to_owned()))
            .expect("the denied signal has its intent.refused receipt");
        let reason = refusal.data["reason"].as_str().unwrap_or_default();
        assert!(
            !reason.contains("no instance subscribes"),
            "a subscriber was refused, not absent: {reason}"
        );
        assert!(reason.contains("admitted=0"), "the refusal carries the admitted count: {reason}");
        let refused_count: usize = reason
            .split("refused=")
            .nth(1)
            .and_then(|tail| tail.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .expect("the refusal carries a numeric refused count");
        assert!(refused_count > 0, "there are real refused subscribers, not no-subscriber: {reason}");
        assert_eq!(
            reason.matches(": refused (").count(),
            refused_count,
            "every refused count is backed by one per-attempt reason: {reason}"
        );
        assert!(reason.contains("pending=0") && reason.contains("unknown=0"), "{reason}");

        // call -> bound program Trigger answers the call.
        let counter = Arc::new(AtomicUsize::new(0));
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "call", r#"{"to":"T2"}"#), completed()]],
            registry_with_counter(counter.clone()),
        );
        let target = rig
            .host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(program_target("", Some("*"))), rig.now)
            .unwrap();
        rig.host.harness_mut().allow(rig.caller, target, "signal").unwrap();
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| counter.load(Ordering::SeqCst) == 1 && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(ok, "call run ({ring:?}) counter={} events={:?}", counter.load(Ordering::SeqCst), rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
        assert_eq!(counter.load(Ordering::SeqCst), 1, "call ran target ({ring:?})");
        assert_eq!(rig.refused(), 0, "call authorized ({ring:?})");
        let counter = Arc::new(AtomicUsize::new(0));
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "call", r#"{"to":"T2"}"#), completed()]],
            registry_with_counter(counter.clone()),
        );
        let target = rig
            .host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(program_target("", Some("*"))), rig.now)
            .unwrap();
        rig.host.harness_mut().allow(rig.caller, target, "signal").unwrap();
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::SIGNAL, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(counter.load(Ordering::SeqCst), 0, "denied call ran target ({ring:?})");
        assert!(rig.refused() >= 1, "denied call refused ({ring:?})");

        // program tool -> same bound program Trigger.
        let counter = Arc::new(AtomicUsize::new(0));
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "program", r#"{"program":"17","function":"predict","args":[]}"#),
                completed(),
            ]],
            registry_with_counter(counter.clone()),
        );
        let target = rig
            .host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(program_target("", Some("*"))), rig.now)
            .unwrap();
        rig.host.harness_mut().allow(rig.caller, target, "signal").unwrap();
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| counter.load(Ordering::SeqCst) == 1 && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(ok, "program run ({ring:?}) counter={} events={:?}", counter.load(Ordering::SeqCst), rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
        assert_eq!(counter.load(Ordering::SeqCst), 1, "program ran ({ring:?})");
        assert_eq!(rig.refused(), 0, "program authorized ({ring:?})");
        let counter = Arc::new(AtomicUsize::new(0));
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "program", r#"{"program":"17","function":"predict","args":[]}"#),
                completed(),
            ]],
            registry_with_counter(counter.clone()),
        );
        let target = rig
            .host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(program_target("", Some("*"))), rig.now)
            .unwrap();
        rig.host.harness_mut().allow(rig.caller, target, "signal").unwrap();
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::SIGNAL, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert_eq!(counter.load(Ordering::SeqCst), 0, "denied program ran ({ring:?})");
        assert!(rig.refused() >= 1, "denied program refused ({ring:?})");

        // reply from a called model round answers the caller; from a round
        // nobody called it is refused.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![
                vec![call("c1", "call", r#"{"to":"T2"}"#), completed()],
                vec![call("c2", "reply", r#"{"answer":42}"#), completed()],
            ],
            Default::default(),
        );
        let mut callee_config = model_config(
            hyperreactor_kernel::contract::config::Ring::Reactor,
            &[],
            false,
            RenewMode::Auto,
        );
        callee_config.source.kind = SourceKind::Signal;
        callee_config.source.external = None;
        callee_config.source.signal = Some(SignalSpec { name: "*".into() });
        callee_config.input.blocks[0].text = "callee".into();
        let callee = rig
            .host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(callee_config), rig.now)
            .unwrap();
        rig.host.harness_mut().allow(rig.caller, callee, "signal").unwrap();
        rig.fire_and_settle();
        assert!(rig.drive_until(|r| r.transport.requests().len() >= 2 && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
        assert_eq!(rig.transport.requests().len(), 2, "call spawned callee round ({ring:?})");
        assert_eq!(rig.refused(), 0, "reply authorized ({ring:?})");
        assert!(rig.round_committed() >= 2, "both rounds committed ({ring:?})");
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "reply", r#"{"answer":42}"#), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.refused() >= 1, "reply outside a call refused ({ring:?})");
    }
}

#[test]
fn w2_5_any_and_track_execute_and_refuse_per_ring() {
    fn candidates() -> Vec<Candidate> {
        vec![
            Candidate {
                object_id: 1,
                kind: "button".into(),
                label: "Go".into(),
                x: 100,
                y: 100,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
            Candidate {
                object_id: 2,
                kind: "button".into(),
                label: "Stop".into(),
                x: 300,
                y: 200,
                w: 40,
                h: 20,
                selected: false,
                generation: 1,
            },
        ]
    }
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        // any: clicks one candidate of the bound set.
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "any", r#"{"ids":[1,2],"count":1}"#),
                completed(),
            ]],
            Default::default(),
        );
        rig.host
            .tools_mut()
            .set_candidates(&candidates(), Scene { namespace: 0, epoch: 1 }, rig.now, 1.0);
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| !r.device.acts().is_empty() && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(ok, "track run ({ring:?}) events={:?}", rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
        assert_eq!(rig.device.acts().len(), 1, "any clicked ({ring:?})");
        assert_eq!(rig.device.acts()[0].op, ActOp::Click);
        assert_eq!(rig.refused(), 0, "any authorized ({ring:?})");
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![
                call("c1", "any", r#"{"ids":[1,2],"count":1}"#),
                completed(),
            ]],
            Default::default(),
        );
        rig.host
            .tools_mut()
            .set_candidates(&candidates(), Scene { namespace: 0, epoch: 1 }, rig.now, 1.0);
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::HID, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.device.acts().is_empty(), "denied any clicked ({ring:?})");
        let refused = rig.refused()
            + rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted).count();
        assert!(refused >= 1, "denied any reported ({ring:?})");

        // track: the tracker bound under the model-facing key clicks.
        let setup_track = |rig: &mut Rig| -> Tracker {
            let track_handle = rig.host.tool_handle("track").expect("track trigger");
            let bounds = Roi::new(0, 0, 64, 48).unwrap();
            let pool = rig.host.tools_mut().view(bounds).expect("view pool");
            let pixels = |icon: bool| {
                let mut p = vec![0u8; 64 * 48 * 4];
                if icon {
                    for y in 8..16 {
                        for x in 8..16 {
                            let at = (y * 64 + x) * 4;
                            p[at] = 255;
                            p[at + 1] = 0;
                            p[at + 2] = 0;
                            p[at + 3] = 255;
                        }
                    }
                }
                p
            };
            {
                let mut guard = pool.lock().unwrap();
                let frame = pixels(true);
                guard
                    .try_publish(rig.now, |dst| {
                        dst.copy_from_slice(&frame);
                        Ok(())
                    })
                    .unwrap();
            }
            let frame = pool.lock().unwrap().latest().unwrap();
            let icon = Arc::new(
                Icon::bgra(8, 8, {
                    let mut p = vec![0u8; 8 * 8 * 4];
                    for px in p.as_chunks_mut::<4>().0 {
                        px.copy_from_slice(&[255, 0, 0, 255]);
                    }
                    p
                }, 8)
                .unwrap(),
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
            .unwrap();
            rig.host
                .tools_mut()
                .bind_track("object:1:last_position", tracker.reference());
            tracker
        };
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "track", r#"{"id":1}"#), completed()]],
            Default::default(),
        );
        let _tracker_keep = setup_track(&mut rig);
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| !r.device.acts().is_empty() && r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(ok, "track run ({ring:?}) events={:?}", rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
        assert_eq!(rig.device.acts().len(), 1, "track clicked ({ring:?})");
        assert_eq!(rig.device.acts()[0].op, ActOp::Click);
        assert_eq!(rig.refused(), 0, "track authorized ({ring:?})");
        if ring == Ring::Reactor {
            let mut limited = Rig::new(
                ring, ALL_TAIL, true,
                vec![vec![
                    call("t", "track", r#"{"id":1}"#),
                    call("s", "speak", r#"{"text":"extra"}"#),
                    completed(),
                ]],
                Default::default(),
            );
            limit_output(&mut limited, 1);
            let _tracker_keep = setup_track(&mut limited);
            limited.fire_and_settle();
            assert_eq!(limited.device.acts().len(), 1);
            assert!(limited.output.spoken().is_empty());
            assert_eq!(limited.refused(), 1);
        }
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "track", r#"{"id":1}"#), completed()]],
            Default::default(),
        );
        let _tracker_keep = setup_track(&mut rig);
        assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::HID, |_, _, _| true));
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        assert!(rig.device.acts().is_empty(), "denied track clicked ({ring:?})");
        let refused = rig.refused()
            + rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted).count();
        assert!(refused >= 1, "denied track reported ({ring:?})");
    }
    let _ = (Verb::Run, scene("x", 1, 1));
}

// ---------------------------------------------------------------------------
// T2 migrated model-entry probes and menu/executor contract controls
// ---------------------------------------------------------------------------

fn audit_rig(op: &str, args: &str) -> Rig {
    Rig::new(
        Ring::Reactor,
        ALL_TAIL,
        true,
        vec![vec![call("c1", op, args), completed()]],
        Default::default(),
    )
}

fn limit_output(rig: &mut Rig, max_actions: u32) {
    use hyperreactor_kernel::contract::ConfigVersion;
    let mut config = rig.host.kernel().config(rig.caller).unwrap().as_ref().clone();
    config.output.max_actions = max_actions;
    rig.host.kernel_mut().replace_config(
        rig.caller, Arc::new(config), ConfigVersion::new(2).unwrap(), rig.now,
    ).unwrap();
}

fn audit_candidates(rig: &mut Rig) {
    let items = [
        Candidate {
            object_id: 1,
            kind: "button".into(),
            label: "Go".into(),
            x: 100,
            y: 100,
            w: 40,
            h: 20,
            selected: false,
            generation: 1,
        },
        Candidate {
            object_id: 2,
            kind: "button".into(),
            label: "Stop".into(),
            x: 300,
            y: 200,
            w: 40,
            h: 20,
            selected: false,
            generation: 1,
        },
    ];
    rig.host
        .tools_mut()
        .set_candidates(&items, Scene { namespace: 0, epoch: 1 }, rig.now, 1.0);
}

#[test]
fn audit_model_only_two() {
    let mut rig = audit_rig("any", r#"{"ids":[2],"count":1}"#);
    audit_candidates(&mut rig);
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| {
        !r.device.acts().is_empty()
            && r.host.rounds().is_empty()
            && r.host.llm_rounds().is_empty()
    }));
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 1, "{acts:?}");
    let point = acts[0].at.as_ref().unwrap();
    assert_eq!(point.x, 320.0, "{acts:?}");
    assert_eq!(point.y, 210.0, "{acts:?}");
    assert_eq!(rig.refused(), 0, "the explicit id was authorized");
}

#[test]
fn audit_model_empty_source() {
    let mut rig = audit_rig("any", r#"{"ids":[1],"count":1}"#);
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
    assert!(rig.device.acts().is_empty(), "no candidates means no click: {:?}", rig.device.acts());
}

#[test]
fn audit_model_missing_id_999_never_clicks_one() {
    let mut rig = audit_rig("any", r#"{"ids":[999],"count":1}"#);
    audit_candidates(&mut rig);
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
    assert!(rig.device.acts().is_empty(), "unknown id produced {:?}", rig.device.acts());
    let unsettled: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("tool.receipt_unsettled".to_owned()))
        .collect();
    assert_eq!(unsettled.len(), 1, "no reservation is visible: {unsettled:?}");
    assert_eq!(unsettled[0].data["disposition"], json!("Unknown"));
}

#[test]
fn audit_model_count_two_is_refused_before_any_click() {
    let mut rig = audit_rig("any", r#"{"ids":[1,2],"count":2}"#);
    audit_candidates(&mut rig);
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
    assert!(rig.device.acts().is_empty(), "count=2 produced {:?}", rig.device.acts());
    let events = rig.host.bus().snapshot(0);
    let reasons: Vec<_> = events
        .iter()
        .filter_map(|event| event.data["reason"].as_str())
        .collect();
    assert!(
        reasons.iter().any(|reason| reason.contains("count must be 1") && reason.contains("multi-select is not supported")),
        "count=2 is explicitly refused by the parser: {reasons:?} / events={:?}",
        events.iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>()
    );
    assert!(
        events.iter().all(|event| !matches!(event.kind, EventKind::ProgramEnqueued | EventKind::ProgramStarted)),
        "the refused command never reached the tool Trigger: {events:?}"
    );
}

#[test]
fn audit_model_duplicate_or_bad_ids_never_click() {
    for command in [
        r#"{"ids":[1,1],"count":1}"#,
        r#"{"ids":[],"count":1}"#,
        r#"{"ids":[0],"count":1}"#,
        r#"{"ids":[1,2],"count":0}"#,
        r#"{"ids":[1,2]}"#,
        r#"{"ids":[1,2],"count":1,"selector":{"ids":[2]}}"#,
    ] {
        let mut rig = audit_rig("any", command);
        audit_candidates(&mut rig);
        rig.fire_and_settle();
        assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
        assert!(rig.device.acts().is_empty(), "{command} produced {:?}", rig.device.acts());
    }
}

#[test]
fn any_tool_menu_matches_the_executable_one_member_contract_in_every_ring() {
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        let mut rig = Rig::new(
            ring,
            ALL_TAIL,
            true,
            vec![vec![call("c1", "any", r#"{"ids":[2],"count":1}"#), completed()]],
            Default::default(),
        );
        audit_candidates(&mut rig);
        rig.fire_and_settle();
        let ok = rig.drive_until(|r| {
            !r.device.acts().is_empty()
                && r.host.rounds().is_empty()
                && r.host.llm_rounds().is_empty()
        });
        assert!(ok, "any is executable in {ring:?}");
        let requests = rig.transport.requests();
        let tools = requests[0].tools.as_ref().expect("Functions catalog");
        let any = tools
            .iter()
            .find(|tool| tool["name"] == "any")
            .unwrap_or_else(|| panic!("any is offered in {ring:?}: {tools:?}"));
        let description = any["description"].as_str().unwrap();
        assert!(
            description.contains("exactly one") && description.contains("multi-select is not supported"),
            "{ring:?} menu describes one member only: {any}"
        );
        assert!(!description.contains("distinct candidates"), "{ring:?}: {any}");
        let parameters = &any["parameters"];
        assert_eq!(parameters["additionalProperties"], json!(false), "{ring:?}: {any}");
        assert_eq!(parameters["required"], json!(["ids", "count"]), "{ring:?}: {any}");
        let count = &parameters["properties"]["count"];
        assert_eq!(count["type"], json!("integer"), "{ring:?}: {any}");
        assert_eq!(count["minimum"], json!(1), "{ring:?}: {any}");
        assert_eq!(count["maximum"], json!(1), "{ring:?}: {any}");
        assert!(
            count["description"].as_str().unwrap().contains("not supported"),
            "{ring:?}: {any}"
        );
        let ids = &parameters["properties"]["ids"];
        assert_eq!(ids["minItems"], json!(1), "{ring:?}: {any}");
        // The model-facing schema must match the parser's MAX_SET (128). The
        // host tool payload selector has its own, separate 256-entry limit.
        assert_eq!(ids["maxItems"], json!(128), "{ring:?}: {any}");
        assert!(
            ids["description"].as_str().unwrap().contains("at most 128"),
            "{ring:?}: {any}"
        );
        assert_eq!(ids["uniqueItems"], json!(true), "{ring:?}: {any}");
        assert!(parameters["properties"].get("selector").is_none(), "the model language does not advertise hidden selector fields: {any}");

        // The visible tool did execute one click on the only permitted id.
        let acts = rig.device.acts();
        assert_eq!(acts.len(), 1, "{ring:?}: {acts:?}");
        assert_eq!(acts[0].at.as_ref().unwrap().x, 320.0, "{ring:?}: {acts:?}");
        assert_eq!(rig.refused(), 0, "{ring:?}");
    }
}

#[test]
fn a_stale_menu_after_revocation_cannot_invoke_the_tool() {
    let mut rig = Rig::new(
        Ring::Reactor,
        ALL_TAIL,
        true,
        vec![vec![call("c1", "any", r#"{"ids":[2],"count":1}"#), completed()]],
        Default::default(),
    );
    audit_candidates(&mut rig);
    // Revoke the caller's HID permission before the round fires. The request
    // still carries the any schema built from the installed handler, but the
    // executable check is the caller's current rights, not the old menu.
    assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::HID, |_, _, _| true));
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()));
    assert!(rig.device.acts().is_empty(), "a revoked caller cannot use the advertised tool: {:?}", rig.device.acts());
    let aborted: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        aborted.iter().any(|event| event.data["reason"] == json!("the caller lacks view or hid")),
        "the refusal names the missing permission: {aborted:?}"
    );
}

#[test]
fn deferred_action_order_requires_a_successful_direct_action_before_a_selector() {
    use hyperreactor_kernel::host::testing::ActScript;
    for (name, args) in [
        ("any", r#"{"ids":[1],"count":1,"after":[1]}"#),
        ("track", r#"{"id":1,"after":[1]}"#),
    ] {
        for failed in [true, false] {
            let mut rig = Rig::new(
                Ring::Reactor,
                ALL_TAIL,
                true,
                vec![vec![
                    call("first", "click", r#"{"x":5,"y":6}"#),
                    call("pick", name, args),
                    call("last", "speak", r#"{"text":"picked","after":[2]}"#),
                    completed(),
                ]],
                Default::default(),
            );
            // The Any target exists. A missing track also exercises refusal
            // in a child that was allowed to start.
            if name == "any" {
                audit_candidates(&mut rig);
            }
            if failed {
                rig.device
                    .script([ActScript::rejected("first action failed")]);
            }
            rig.fire_and_settle();
            let events = rig.host.bus().snapshot(0);
            let programs = events
                .iter()
                .filter(|e| e.kind == EventKind::ProgramStarted)
                .count();
            assert_eq!(programs, usize::from(!failed), "{name} failed={failed}");
            let picked = !failed && name == "any";
            assert_eq!(rig.device.acts().len(), if picked { 2 } else { 1 });
            assert_eq!(rig.output.spoken().len(), usize::from(picked));
            assert_eq!(rig.refused(), if picked { 0 } else { 2 });
        }
    }
}

#[test]
fn deferred_action_order_waits_for_a_selector_started_on_a_reopened_stream() {
    use hyperreactor_kernel::host::testing::ActScript;
    for applied in [true, false] {
        let child = json!({
            "source":{"kind":"external","external":{"channel":"later"}},
            "limits":{"max_fires":10,"expires_at_us":10000000},
            "input":{"blocks":[{"kind":"text","text":"later"}]},
            "lifecycle":{"renew_mode":"auto"}
        });
        let mut rig = Rig::new(
            Ring::System,
            ALL_TAIL,
            true,
            vec![vec![
                call(
                    "create",
                    "tg",
                    &json!({"cmd":format!("new self {child}")}).to_string(),
                ),
                call("pick", "any", r#"{"ids":[1],"count":1,"after":[1]}"#),
                call("last", "speak", r#"{"text":"confirmed","after":[2]}"#),
                completed(),
            ]],
            Default::default(),
        );
        audit_candidates(&mut rig);
        rig.device.hold_acts(true);
        rig.deliver();
        for _ in 0..2000 {
            rig.now += 1_000;
            rig.host.step(rig.now);
            if !rig.device.held_tickets().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        assert_eq!(rig.device.held_tickets().len(), 1);
        for _ in 0..20 {
            rig.now += 1_000;
            rig.host.step(rig.now);
        }
        assert!(rig.output.spoken().is_empty());
        assert!(rig.host.llm_rounds().iter().any(|r| {
            r.reopened && !r.pending_calls.is_empty() && !r.can_advance(rig.host.kernel())
        }));
        let ticket = rig.device.held_tickets()[0];
        let result = if applied {
            ActScript::applied()
        } else {
            ActScript::uncertain("no receipt")
        };
        assert!(rig.device.answer_held(ticket, result));
        assert!(rig.drive_until(|_| true));
        assert_eq!(rig.device.acts().len(), 1);
        assert_eq!(rig.output.spoken().len(), usize::from(applied));
        assert_eq!(
            rig.host
                .bus()
                .snapshot(0)
                .iter()
                .filter(|e| e.kind == EventKind::ProgramStarted)
                .count(),
            1
        );
    }
}

#[test]
fn model_wait_barrier_holds_for_a_selector_reply() {
    check_wait_order(vec![call("pick", "any", r#"{"ids":[1],"count":1}"#)]);
}

#[test]
fn model_wait_barrier_holds_for_an_action_queued_after_commit_work() {
    let child = json!({
        "source":{"kind":"external","external":{"channel":"later"}},
        "limits":{"max_fires":10,"expires_at_us":10000000},
        "input":{"blocks":[{"kind":"text","text":"later"}]},
        "lifecycle":{"renew_mode":"auto"}
    });
    check_wait_order(vec![
        call(
            "create",
            "tg",
            &json!({"cmd":format!("new self {child}")}).to_string(),
        ),
        call("first", "click", r#"{"x":1,"y":2,"after":[1]}"#),
    ]);
}

#[test]
fn model_wait_barrier_preserves_after_across_repeated_waits_and_a_reopen() {
    use hyperreactor_kernel::host::testing::ActScript;
    let child = json!({
        "source":{"kind":"external","external":{"channel":"later"}},
        "limits":{"max_fires":10,"expires_at_us":10000000},
        "input":{"blocks":[{"kind":"text","text":"later"}]},
        "lifecycle":{"renew_mode":"auto"}
    });
    for success in [true, false] {
        let mut rig = Rig::new(
            Ring::System,
            ALL_TAIL,
            true,
            vec![vec![
                call("first", "click", r#"{"x":1,"y":2}"#),
                call("wait1", "wait", r#"{"ms":1}"#),
                call(
                    "create",
                    "tg",
                    &json!({"cmd":format!("new self {child}")}).to_string(),
                ),
                call("wait2", "wait", r#"{"ms":1}"#),
                call("wait3", "wait", r#"{"ms":1}"#),
                call("last", "speak", r#"{"text":"confirmed","after":[1,3]}"#),
                completed(),
            ]],
            Default::default(),
        );
        if !success {
            rig.device.script([ActScript::rejected("not applied")]);
        }
        rig.fire_and_settle();
        assert_eq!(rig.device.acts().len(), 1);
        assert_eq!(rig.output.spoken().len(), usize::from(success));
        assert_eq!(rig.round_committed(), 1);
    }
}

fn check_wait_order(mut script: Vec<Step>) {
    use hyperreactor_kernel::host::testing::ActScript;
    script.extend([
        call("wait", "wait", r#"{"ms":1}"#),
        call("last", "speak", r#"{"text":"settled"}"#),
        completed(),
    ]);
    let mut rig = Rig::new(
        Ring::System,
        ALL_TAIL,
        true,
        vec![script],
        Default::default(),
    );
    audit_candidates(&mut rig);
    rig.device.hold_acts(true);
    rig.deliver();
    for _ in 0..2000 {
        rig.now += 1_000;
        rig.host.step(rig.now);
        if !rig.device.held_tickets().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(rig.device.held_tickets().len(), 1);
    for _ in 0..20 {
        rig.now += 1_000;
        rig.host.step(rig.now);
    }
    assert!(
        rig.output.spoken().is_empty(),
        "the action preceding wait has not settled"
    );
    assert!(
        rig.host
            .llm_rounds()
            .iter()
            .any(|r| r.barrier.is_some() && !r.can_advance(rig.host.kernel()))
    );
    let ticket = rig.device.held_tickets()[0];
    assert!(
        rig.device
            .answer_held(ticket, ActScript::rejected("not applied"))
    );
    assert!(rig.drive_until(|_| true));
    assert_eq!(rig.device.acts().len(), 1);
    // Wait requires settlement. Unlike after, it does not demand success.
    assert_eq!(rig.output.spoken(), ["settled"]);
    assert_eq!(rig.round_committed(), 1);
}

#[test]
fn selector_budget_is_not_refunded_when_the_child_finds_no_member() {
    let mut rig = Rig::new(
        Ring::Reactor,
        ALL_TAIL,
        true,
        vec![vec![
            call("missing", "any", r#"{"ids":[77],"count":1}"#),
            call("second", "any", r#"{"ids":[1],"count":1}"#),
            completed(),
        ]],
        Default::default(),
    );
    limit_output(&mut rig, 1);
    audit_candidates(&mut rig);
    rig.fire_and_settle();
    assert!(rig.device.acts().is_empty());
    let events = rig.host.bus().snapshot(0);
    assert_eq!(events.iter().filter(|e| e.kind == EventKind::ProgramStarted).count(), 1);
    assert!(events.iter().any(|e| {
        e.kind == EventKind::Other("intent.refused".into())
            && e.data["reason"] == "the round reached its action limit"
    }));
}

#[test]
fn selector_budget_is_shared_with_direct_effects_without_double_counting_receipts() {
    let script = || vec![
        call("pick", "any", r#"{"ids":[1],"count":1}"#),
        call("say", "speak", r#"{"text":"extra"}"#),
        completed(),
    ];
    for (max, authorized) in [(1, true), (2, true), (1, false)] {
        let mut rig = Rig::new(
            Ring::Reactor, ALL_TAIL, true, vec![script(), script()], Default::default(),
        );
        limit_output(&mut rig, max);
        if !authorized {
            assert!(rig.host.kernel_mut().revoke(None, rig.caller, Rights::SIGNAL, |_, _, _| true));
        }
        audit_candidates(&mut rig);
        for _ in 0..2 {
            rig.fire_and_settle();
        }
        let speak = !authorized || max == 2;
        assert_eq!(rig.device.acts().len(), if authorized { 2 } else { 0 });
        assert_eq!(rig.output.spoken().len(), if speak { 2 } else { 0 }, "max={max}, authorized={authorized}");
        assert_eq!(rig.refused(), if max == 2 { 0 } else { 2 });
        let events = rig.host.bus().snapshot(0);
        let committed: Vec<_> = events.iter().filter(|e| {
            e.kind == EventKind::RoundCommitted && e.trigger == Some(rig.caller)
        }).collect();
        assert_eq!(committed.len(), 2);
        for event in committed {
            // The child owns its click. Only a directly submitted speak
            // belongs in the parent model's device ledger.
            assert_eq!(event.data["effects"], u64::from(speak));
            assert_eq!(event.data["effect_ledger"]["queued"], u64::from(speak));
        }
    }
}

#[test]
fn model_any_calls_without_a_shared_task_remain_independent_rounds() {
    let mut rig = Rig::new(
        Ring::Reactor,
        ALL_TAIL,
        true,
        vec![
            vec![call("c1", "any", r#"{"ids":[1],"count":1}"#), completed()],
            vec![call("c2", "any", r#"{"ids":[1],"count":1}"#), completed()],
        ],
        Default::default(),
    );
    audit_candidates(&mut rig);

    rig.fire_and_settle();
    assert!(rig.drive_until(|r| {
        r.device.acts().len() == 1
            && r.host.rounds().is_empty()
            && r.host.llm_rounds().is_empty()
    }));

    // A second model round without any shared-task declaration is a new
    // logical task. It may operate the same Go member again; the host must not
    // turn every rounds' clicks into one global exclusion.
    rig.fire_and_settle();
    assert!(rig.drive_until(|r| {
        r.device.acts().len() == 2
            && r.host.rounds().is_empty()
            && r.host.llm_rounds().is_empty()
    }));
    let acts = rig.device.acts();
    assert_eq!(acts.len(), 2, "two independent model rounds click independently: {acts:?}");
    assert_eq!(acts[0].at, acts[1].at, "both rounds chose the same Go member");
    assert_eq!(rig.refused(), 0, "both rounds were authorized");
}
