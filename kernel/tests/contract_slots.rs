//! Contract-configured instances as endpoints: program, named-function and
//! Kernel Program targets queue, run and reply; signal and external sources
//! receive by name; hot cutover; renew modes; the two replacement leftovers.
//! Nothing in the public API panics on a contract slot.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Outcome, Rights, Ring,
    contract::{
        ConfigEventKind, ConfigVersion, Status, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, KERNEL_PROGRAM_ID, Policy, ProgramRef, RenewMode,
            RpmClass, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::{Access, Builtin, Entry},
    harness::schema,
    inference::Protocol,
    programs::{self, Invocation},
    prompt::{Block, CachePoint},
    signals::Poll,
    tools::Action,
    triggers::{Event, ReplaceError, Source, Target, Trigger},
};
use serde_json::json;
use std::sync::Arc;

const MS: u64 = 1_000;

fn external(channel: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c
}
fn signal(name: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: name.to_string(),
    });
    c
}
fn periodic(first_ms: u64, period_ms: u64) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Periodic;
    c.source.first_ms = Some(first_ms);
    c.source.period_ms = Some(period_ms);
    c.limits.budget.rpm_class = RpmClass::Reserved;
    c
}
fn text(c: &TriggerConfig, value: &str) -> TriggerConfig {
    let mut c = c.clone();
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: value.to_string(),
        ..Default::default()
    }];
    c
}
fn to_function(mut c: TriggerConfig, id: u64, function: &str) -> TriggerConfig {
    c.target.kind = TargetKind::Program;
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_string(),
    });
    c
}
fn to_kernel(c: TriggerConfig, method: Builtin) -> TriggerConfig {
    to_function(c, KERNEL_PROGRAM_ID, method.name())
}
fn revision_limits() -> programs::Limits {
    programs::Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: programs::Policy::Ordered,
        rights: Rights::ALL,
    }
}
/// A program with a concurrent `predict` and an exclusive `reset`.
fn install(k: &mut Kernel, id: u64) {
    assert!(k.install_program(id, revision_limits()));
    for (name, access) in [
        ("predict", Access::Concurrent(2.try_into().unwrap())),
        ("reset", Access::Exclusive),
    ] {
        assert!(
            k.export(
                id,
                name,
                Entry {
                    access,
                    default: programs::Policy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .is_some()
        );
    }
}
fn reg(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap_or_else(|e| panic!("registration failed: {e}"))
}
fn version(n: u64) -> ConfigVersion {
    ConfigVersion::new(n).expect("versions start at 1")
}
/// The sources of delivered rounds, in delivery order; every round is failed.
fn sources(k: &mut Kernel, turns: Vec<hyperreactor_kernel::Turn>) -> Vec<Handle> {
    let out = turns.iter().map(|t| t.source()).collect();
    for t in turns {
        k.fail(t);
    }
    out
}
fn fire_external(k: &mut Kernel, h: Handle, channel: &str, now: u64) -> hyperreactor_kernel::Turn {
    k.trigger(
        h,
        Event::ExternalChannel {
            channel: channel.to_string(),
        },
        now,
        || true,
    )
    .expect("the round starts")
}

#[test]
fn program_output_limits_follow_the_fired_version_and_survive_collection_and_twins() {
    use hyperreactor_kernel::tools::Error;
    let mut k = Kernel::new(2);
    install(&mut k, 17);
    let mut config = to_function(external("go"), 17, "predict");
    config.target.policy = Policy::Parallel;
    config.schedule.max_inflight = Some(2);
    config.output.actions = vec!["display".into()];
    config.output.max_actions = 1;
    let h = reg(&mut k, 0, config.clone());
    let old = fire_external(&mut k, h, "go", 1);
    config.output.actions = vec!["speak".into()];
    config.output.max_actions = 2;
    k.replace_config(h, Arc::new(config), version(2), 2).unwrap();
    let new = fire_external(&mut k, h, "go", 3);
    for turn in [old, new] {
        k.enqueue_program(Invocation { turn, event: 0 }).unwrap();
    }
    let old = k.next_program(17, 4, |_| panic!()).unwrap().turn;
    let new = k.next_program(17, 4, |_| panic!()).unwrap().turn;
    let display = || Action::Display { text: "old".into() };
    let speak = || Action::Speak { text: "new".into() };
    assert_eq!(k.program_effect(&old, speak(), 4), Err(Error::Invalid));
    assert_eq!(k.program_effect(&new, display(), 4), Err(Error::Invalid));
    for (turn, action) in [(&old, display()), (&new, speak()), (&new, speak())] {
        let stream = k.program_effect(turn, action, 5).unwrap();
        let job = k.next_job(5).unwrap().unwrap();
        k.job_done(job.ticket, true, 5).unwrap();
        k.collect_local(stream).unwrap();
    }
    assert_eq!(k.program_effect(&old.twin(), display(), 6), Err(Error::Limit));
    assert_eq!(k.program_effect(&new, speak(), 6), Err(Error::Limit));
    assert!(k.program_action(old.twin(), display(), 6).is_err());
    assert!(k.next_job(6).unwrap().is_none());
    k.finish(old, Decision::Renew);
    k.finish(new, Decision::Renew);
}

#[test]
fn program_output_counts_failed_and_final_actions_but_not_refused_submissions() {
    use hyperreactor_kernel::tools::Error;
    let mut k = Kernel::new(1);
    install(&mut k, 17);
    let mut config = to_function(external("go"), 17, "predict");
    config.output.actions = vec!["fill".into(), "dblclick".into()];
    config.output.max_actions = 2;
    let h = reg(&mut k, 0, config);
    let turn = fire_external(&mut k, h, "go", 1);
    k.enqueue_program(Invocation { turn, event: 0 }).unwrap();
    let turn = k.next_program(17, 2, |_| panic!()).unwrap().turn;
    let click = || Action::DblClick { x: 1, y: 2 };
    let turn = k.program_action(turn, Action::Capture, 3).unwrap_err();
    let fill = Action::FillAt { x: 2, y: 3, text: "hello".into() };
    let first = k.program_effect(&turn, fill, 4).unwrap();
    let job = k.next_job(4).unwrap().unwrap();
    k.job_done(job.ticket, false, 4).unwrap();
    k.collect_local(first).unwrap();
    let twin = turn.twin();
    let last = k.program_action(turn, click(), 5).unwrap();
    assert_eq!(k.program_effect(&twin, click(), 5), Err(Error::Limit));
    let job = k.next_job(5).unwrap().unwrap();
    k.job_done(job.ticket, true, 5).unwrap();
    k.collect_program(last, Decision::Renew).unwrap();
    assert_eq!(k.program_effect(&twin, click(), 6), Err(Error::Invalid));
    assert!(k.next_job(6).unwrap().is_none());
}

#[test]
fn contract_program_targets_queue_run_and_reply() {
    let mut k = Kernel::new(8);
    install(&mut k, 17);
    let predict = k.resolve(17, "predict").unwrap();
    // `target.policy` decides the lane: ordered and exclusive serialize the
    // rounds of one instance, shared lets them run together.
    for (slot, policy, serialized) in [
        (0, Policy::Ordered, true),
        (1, Policy::Exclusive, true),
        (2, Policy::Parallel, false),
    ] {
        let mut c = to_function(external("bridge"), 17, "predict");
        c.target.policy = policy;
        c.schedule.max_inflight = Some(2);
        let h = reg(&mut k, slot, c);
        assert_eq!(k.target(h), Some(predict));
        let first = fire_external(&mut k, h, "bridge", 1);
        let second = fire_external(&mut k, h, "bridge", 2);
        assert!(k.enqueue_program(Invocation { turn: first, event: 1 }).is_ok());
        assert!(k.enqueue_program(Invocation { turn: second, event: 2 }).is_ok());
        let run = k.next_program(17, 3, |_| panic!()).unwrap();
        let queued = k.next_program(17, 3, |_| panic!());
        assert_eq!(queued.is_none(), serialized);
        let effect = k
            .program_effect(&run.turn, Action::Display { text: "ok".into() }, 3)
            .expect("a program instance may emit an intermediate effect");
        let job = k.next_job(3).unwrap().expect("the effect reaches a device");
        k.job_done(job.ticket, true, 3).unwrap();
        k.collect_local(effect).unwrap();
        assert_eq!(k.finish(run.turn, Decision::Renew), Outcome::Continued);
        let run = match queued {
            Some(run) => run,
            None => k.next_program(17, 4, |_| panic!()).unwrap(),
        };
        k.finish(run.turn, Decision::Silent);
    }
    // A Kernel Program instance goes through the program lane like any other.
    let kernel_slot = reg(&mut k, 3, to_kernel(signal("click"), Builtin::Scroll));
    let t = k
        .trigger(
            kernel_slot,
            Event::Signal {
                name: "click".to_string(),
            },
            5,
            || panic!("no model round"),
        )
        .unwrap();
    assert_eq!(t.target(), Target::Kernel(Builtin::Scroll));
    assert!(k.enqueue_program(Invocation { turn: t, event: 3 }).is_ok());
    let run = k.next_program(KERNEL_PROGRAM_ID, 5, |_| panic!()).unwrap();
    let s = k
        .program_action(run.turn, Action::Scroll { dx: 0, dy: 120 }, 5)
        .unwrap();
    let job = k.next_job(5).unwrap().unwrap();
    assert!(matches!(job.action, Action::Scroll { dx: 0, dy: 120 }));
    k.job_done(job.ticket, true, 6).unwrap();
    k.collect_result(s, Decision::Silent, json!(null)).unwrap();

    // Nothing panics: a model round and a plain slot are no program invocation,
    // and an unknown program has no lane.
    let llm = reg(&mut k, 4, external("host"));
    let t = fire_external(&mut k, llm, "host", 7);
    assert!(k.program_effect(&t, Action::Display { text: "x".into() }, 7).is_err());
    let t = k
        .enqueue_program(Invocation { turn: t, event: 4 })
        .expect_err("a model round is no invocation")
        .turn;
    k.fail(t);
    let plain = k.register(5, Rights::ALL).unwrap();
    let t = k.dispatch(plain).unwrap();
    let t = k
        .enqueue_program(Invocation { turn: t, event: 5 })
        .expect_err("a plain slot is no invocation")
        .turn;
    k.fail(t);
    assert!(k.next_program(99, 7, |_| panic!()).is_none());
    assert_eq!(k.drain_program(99, |_| {}), 0);
}

#[test]
fn contract_signal_endpoints_receive_calls_and_named_signals() {
    let mut k = Kernel::new(8);
    install(&mut k, 17);
    let named_ep = reg(&mut k, 0, to_function(signal("predict"), 17, "predict"));
    let other = reg(&mut k, 1, to_function(signal("other"), 17, "predict"));
    let host = reg(&mut k, 2, external("host"));
    let wildcard = reg(&mut k, 3, to_function(signal("*"), 17, "predict"));
    let predict = k.resolve(17, "predict").unwrap();
    let caller = fire_external(&mut k, host, "host", 1);
    assert!(k.set_call_grant(host, predict, true));
    // A call by handle reaches an endpoint without a name, and its reply
    // comes back on the channel of the invocation that was dequeued.
    let (child, rx) = k
        .call(&caller, wildcard, json!({"x": 1}), 2, |_, _| true, || panic!())
        .unwrap();
    assert_eq!(child.source(), wildcard);
    assert_eq!(rx.poll(&k, &caller), Poll::Pending);
    assert!(k.enqueue_program(Invocation { turn: child, event: 0 }).is_ok());
    let mut run = k.next_program(17, 2, |_| panic!()).unwrap();
    assert!(k.reply(&mut run.turn, json!(14)));
    assert_eq!(rx.poll(&k, &caller), Poll::Returned(json!(14)));
    k.finish(run.turn, Decision::Renew);
    // The name in the configuration reaches the endpoint that carries it and
    // the wildcard one; another name reaches its own endpoint and the wildcard.
    let named = k.signal_named(&caller, "predict", 3, |_, _| true, || panic!());
    assert_eq!(sources(&mut k, named), [named_ep, wildcard]);
    let others = k.signal_named(&caller, "other", 3, |_, _| true, || panic!());
    assert_eq!(sources(&mut k, others), [other, wildcard]);
    // The handle-addressed form reaches a named endpoint not at all.
    assert!(k.signal(&caller, named_ep, 4, |_, _| true, || panic!()).is_none());
    let by_handle = k
        .signal(&caller, wildcard, 4, |_, _| true, || panic!())
        .unwrap();
    assert_eq!(by_handle.source(), wildcard);
    k.fail(by_handle);
    // An external instance is no signal endpoint.
    assert!(k.call(&caller, host, json!(1), 4, |_, _| true, || true).is_none());
    k.fail(caller);
    // An external channel reaches the instance that names it.
    let turned = k.deliver(
        Event::ExternalChannel {
            channel: "host".to_string(),
        },
        6,
        |_| true,
    );
    assert_eq!(turned.len(), 1, "the host channel is named by one instance");
    for turn in turned {
        k.fail(turn);
    }
}
// Program revision cutover is implemented by the Windows managed-program
// module. Keep the platform-neutral contract tests above available on Unix,
// while compiling these managed route checks only where that module exists.
#[cfg(windows)]
#[test]
fn retarget_moves_contract_slots_and_in_flight_rounds_keep_their_target() {
    let mut k = Kernel::new(8);
    install(&mut k, 17);
    install(&mut k, 18);
    assert!(k.install_program(
        19,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    let h = reg(&mut k, 0, to_function(signal("predict"), 17, "predict"));
    let old = k.resolve(17, "predict").unwrap();
    let new = k.resolve(18, "predict").unwrap();
    assert_eq!(k.bound_triggers(17), 1);
    // A bound program is frozen: its entries cannot change under the instance.
    assert!(
        k.export(
            17,
            "extra",
            Entry {
                access: Access::Exclusive,
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .is_none()
    );
    let in_flight = k
        .trigger(
            h,
            Event::Signal {
                name: "predict".to_string(),
            },
            1,
            || panic!("no model round"),
        )
        .unwrap();
    assert_eq!(in_flight.target(), old);
    let limits = programs::Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: programs::Policy::Ordered,
        rights: Rights::ALL,
    };
    assert!(k.retarget_allowed(17, 18, &limits));
    assert_eq!(k.retarget_program(17, 18), Some(1));
    // The cutover is parked until the in-flight round returns.
    assert_eq!(k.target(h), Some(old));
    k.fail(in_flight);
    assert_eq!(k.target(h), Some(new));
    assert_eq!(k.bound_triggers(17), 0);
    assert_eq!(k.bound_triggers(18), 1);
    let next = k
        .trigger(
            h,
            Event::Signal {
                name: "predict".to_string(),
            },
            2,
            || panic!("no model round"),
        )
        .unwrap();
    assert_eq!(next.target(), new);
    k.fail(next);
    // A revision without the entry is refused before anything is written.
    assert!(!k.retarget_allowed(18, 19, &limits));
    assert_eq!(k.retarget_program(18, 19), None);
    assert_eq!(k.target(h), Some(new));
    let kinds: Vec<ConfigEventKind> = k
        .drain_events()
        .into_iter()
        .map(|e| e.kind)
        .filter(|kind| *kind == ConfigEventKind::Edited)
        .collect();
    assert_eq!(kinds.len(), 1);
}

#[cfg(windows)]
#[test]
fn retarget_keeps_accepted_edits_and_delivers_the_new_entry_after_drain() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    install(&mut k, 18);
    let h = reg(&mut k, 0, to_function(external("old"), 17, "predict"));
    let running = fire_external(&mut k, h, "old", 1);
    let edit = Arc::new(to_function(external("updated"), 17, "reset"));
    k.replace_config(h, edit.clone(), version(2), 2).unwrap();
    assert_eq!(k.config_version(h), Some(1));
    assert_eq!(k.retarget_program(17, 18), Some(1));
    assert_eq!(Some(running.target()), k.resolve(17, "predict"));
    assert_eq!(k.config_version(h), Some(1));
    assert!(matches!(
        k.replace_config(h, edit, version(3), 3),
        Err(ReplaceError::Version { current, .. }) if current == version(3)
    ));
    k.fail(running);
    assert_eq!(k.config_version(h), Some(3));
    assert_eq!(k.target(h), k.resolve(18, "reset"));
    assert!(fire_external_opt(&mut k, h, "old", 4).is_none());
    let turn = fire_external(&mut k, h, "updated", 5);
    k.enqueue_program(Invocation { turn, event: 9 }).unwrap();
    assert!(k.next_program(17, 6, |_| panic!()).is_none());
    let call = k.next_program(18, 6, |_| panic!()).unwrap();
    assert_eq!(Some(call.turn.target()), k.resolve(18, "reset"));
    assert_eq!(call.event, 9);
    k.fail(call.turn);
}

#[cfg(windows)]
#[test]
fn retarget_leaves_a_parked_redirect_to_an_unrelated_revision_alone() {
    let mut k = Kernel::new(4);
    for id in [17, 18, 19] {
        install(&mut k, id);
    }
    let h = reg(&mut k, 0, to_function(external("go"), 17, "predict"));
    let running = fire_external(&mut k, h, "go", 1);
    let redirect = Arc::new(to_function(external("go"), 19, "reset"));
    k.replace_config(h, redirect, version(2), 2).unwrap();
    assert_eq!(k.retarget_program(17, 18), Some(0));
    k.fail(running);
    assert_eq!(k.config_version(h), Some(2));
    assert_eq!(k.target(h), k.resolve(19, "reset"));
}

#[cfg(windows)]
#[test]
fn retarget_follows_a_pending_model_to_program_transition() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    install(&mut k, 18);
    let h = k
        .register_config(
            0,
            Ring::Reactor,
            Rights::FIRE | Rights::INFERENCE,
            Arc::new(external("go")),
            0,
        )
        .unwrap();
    let running = fire_external(&mut k, h, "go", 1);
    let next = Arc::new(to_function(external("go"), 17, "predict"));
    k.replace_config(h, next, version(2), 2).unwrap();
    assert!(!k.permits(h, Rights::RUN));
    assert!(k.retarget_allowed(17, 18, &revision_limits()));
    assert_eq!(k.retarget_program(17, 18), Some(1));
    assert_eq!(running.target(), Target::Llm);
    assert!(!k.permits(h, Rights::RUN));
    k.fail(running);
    assert!(k.permits(h, Rights::RUN));
    assert_eq!(k.config_version(h), Some(3));
    assert_eq!(k.target(h), k.resolve(18, "predict"));
}

#[cfg(windows)]
#[test]
fn retarget_refuses_to_regrant_run_to_a_revoked_pending_target() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    install(&mut k, 18);
    let h = reg(&mut k, 0, external("go"));
    let running = fire_external(&mut k, h, "go", 1);
    let next = Arc::new(to_function(external("go"), 17, "predict"));
    k.replace_config(h, next, version(2), 2).unwrap();
    assert!(k.revoke(None, h, Rights::RUN, |_, _, _| true));
    assert!(!k.retarget_allowed(17, 18, &revision_limits()));
    assert_eq!(k.retarget_program(17, 18), None);
    k.fail(running);
    assert!(!k.permits(h, Rights::RUN));
    assert!(fire_external_opt(&mut k, h, "go", 3).is_none());
}

#[cfg(windows)]
#[test]
fn retarget_rollback_before_drain_cancels_the_pending_cutover() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    install(&mut k, 18);
    let h = reg(&mut k, 0, to_function(external("go"), 17, "predict"));
    let running = fire_external(&mut k, h, "go", 1);
    assert_eq!(k.retarget_program(17, 18), Some(1));
    assert_eq!(k.retarget_program(18, 17), Some(1));
    assert_eq!(k.config_version(h), Some(3));
    k.fail(running);
    assert_eq!(k.target(h), k.resolve(17, "predict"));
    assert_eq!(k.config_version(h), Some(3));
}

#[cfg(windows)]
#[test]
fn retarget_checks_a_pending_pin_before_moving_any_peer() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    install(&mut k, 18);
    assert!(k.set_program_version(18, 2));
    let peer = reg(&mut k, 0, to_function(external("peer"), 17, "predict"));
    let h = reg(&mut k, 1, to_function(external("go"), 17, "predict"));
    let running = fire_external(&mut k, h, "go", 1);
    let mut pinned = to_function(external("go"), 17, "reset");
    pinned.target.program.as_mut().unwrap().version = Some(1);
    k.replace_config(h, Arc::new(pinned), version(2), 2)
        .unwrap();
    assert!(!k.retarget_allowed(17, 18, &revision_limits()));
    assert_eq!(k.retarget_program(17, 18), None);
    assert_eq!(k.target(peer), k.resolve(17, "predict"));
    assert_eq!(k.config_version(peer), Some(1));
    k.fail(running);
    assert_eq!(k.target(h), k.resolve(17, "reset"));
    assert_eq!(k.config_version(h), Some(2));
}

#[test]
fn an_executor_calls_a_contract_endpoint_and_its_expiry_follows_the_executor() {
    let mut k = Kernel::new(8);
    install(&mut k, 17);
    // The route of an executor is handle-addressed: it reaches an endpoint
    // without a name.
    let endpoint = reg(&mut k, 0, to_function(signal("*"), 17, "predict"));
    let predict = k.resolve(17, "predict").unwrap();
    let cp = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
    let routes = || vec![("invoice".to_string(), endpoint)];
    let exec = k
        .register_executor(
            1,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: 5_000_000,
                max_fires: 2.try_into().unwrap(),
                policy: None,
            },
            cp.clone(),
            vec![Block::Text("go".into())],
            routes(),
        )
        .unwrap();
    let mut t = k.trigger(exec, Event::External, 0, || true).unwrap();
    assert!(k.set_call_grant(exec, predict, true));
    let child = k
        .run_macro(&mut t, r#"{"op":"invoice"}"#, 1, |_, _| true, || true)
        .unwrap();
    assert_eq!(child.source(), endpoint);
    k.fail(child);
    k.fail(t);
    // A short-lived executor cannot call after its own expiry.
    let brief = k
        .register_executor(
            2,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: 100,
                max_fires: 2.try_into().unwrap(),
                policy: None,
            },
            cp,
            vec![Block::Text("go".into())],
            routes(),
        )
        .unwrap();
    let mut t = k.trigger(brief, Event::External, 0, || true).unwrap();
    assert!(k.set_call_grant(brief, predict, true));
    assert!(
        k.run_macro(&mut t, r#"{"op":"invoice"}"#, 100, |_, _| true, || true)
            .is_none()
    );
    k.fail(t);
}

#[test]
fn renew_modes_decide_what_keeps_an_instance_running() {
    // explicit: a normal round without a renewal asks for confirmation.
    let mut k = Kernel::new(8);
    let h = reg(&mut k, 0, external("host"));
    let t = fire_external(&mut k, h, "host", 1);
    assert!(!t.is_grace());
    assert_eq!(k.finish(t, Decision::Silent), Outcome::ScheduleGrace);
    assert_eq!(k.state(h).unwrap().status(), Status::PendingGrace);
    // The confirmation round consumes no fire.
    let g = k.trigger(h, Event::Grace, 2, || true).unwrap();
    assert!(g.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(g, Decision::Silent), Outcome::Stopped);
    // A renewal of a normal round keeps it running.
    let h = reg(&mut k, 1, external("host"));
    let t = fire_external(&mut k, h, "host", 3);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert_eq!(k.state(h).unwrap().status(), Status::Running);

    // auto: a normal round keeps the instance running whatever the model says.
    let mut k = Kernel::new(8);
    let mut c = external("host");
    c.lifecycle.renew_mode = RenewMode::Auto;
    let h = reg(&mut k, 0, c);
    let t = fire_external(&mut k, h, "host", 1);
    assert_eq!(k.finish(t, Decision::Silent), Outcome::Continued);
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    let t = fire_external(&mut k, h, "host", 2);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);

    // once: one round, then the instance ends without a terminal status.
    let mut k = Kernel::new(8);
    let mut c = external("host");
    c.lifecycle.renew_mode = RenewMode::Once;
    c.limits.max_fires = Some(5);
    let h = reg(&mut k, 0, c);
    let t = fire_external(&mut k, h, "host", 1);
    assert!(fire_external_opt(&mut k, h, "host", 2).is_none(), "no second round");
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert!(k.state(h).is_none_or(|s| s.status() == Status::Revoked));
    assert!(
        k.drain_events()
            .iter()
            .all(|e| !matches!(e.kind, ConfigEventKind::Exhausted | ConfigEventKind::Revoked))
    );

    // lifecycle.grace: every round is still a confirmation, but a source
    // event on it is charged like any other round.
    let mut k = Kernel::new(8);
    let mut c = external("host");
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(1);
    let h = reg(&mut k, 0, c);
    let t = fire_external(&mut k, h, "host", 1);
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Silent), Outcome::Stopped);
    // A renewed confirmation continues only while budget remains; each
    // confirmation round consumes one fire and the last one ends exhausted.
    let mut c = external("host");
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(3);
    let h = reg(&mut k, 1, c);
    let t = fire_external(&mut k, h, "host", 2);
    assert!(t.is_grace());
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert_eq!(k.state(h).unwrap().fires(), 1);
    let t = fire_external(&mut k, h, "host", 3);
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 2);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let t = fire_external(&mut k, h, "host", 4);
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 3);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert!(fire_external_opt(&mut k, h, "host", 5).is_none());
}

fn fire_external_opt(k: &mut Kernel, h: Handle, channel: &str, now: u64) -> Option<hyperreactor_kernel::Turn> {
    k.trigger(
        h,
        Event::ExternalChannel {
            channel: channel.to_string(),
        },
        now,
        || panic!("no model round"),
    )
}

#[test]
fn a_parked_replacement_is_cancelled_by_the_effective_configuration() {
    let mut k = Kernel::new(4);
    install(&mut k, 17);
    let old = Arc::new(text(&periodic(0, 100), "one"));
    let h = k
        .register_config(0, Ring::Reactor, Rights::ALL, old.clone(), 0)
        .unwrap();
    // The kernel normalizes identity at registration: compare with its own Arc.
    let old = k.config(h).unwrap().clone();
    let in_flight = k.trigger(h, Event::Timer, 10 * MS, || true).unwrap();
    let next_due = k.next_due_us(h);
    // A target change waits for the in-flight round.
    assert!(
        k.replace_config(h, Arc::new(to_function((*old).clone(), 17, "predict")), version(2), 10 * MS)
            .is_ok()
    );
    assert!(std::sync::Arc::ptr_eq(&k.config(h).unwrap().clone(), &old));
    // Sending the effective configuration back with a higher version cancels it.
    assert!(k.replace_config(h, old.clone(), version(3), 11 * MS).is_ok());
    assert_eq!(k.config_version(h), Some(3));
    assert_eq!(k.next_due_us(h), next_due);
    // A delayed retry of either accepted version cannot re-park the target.
    for stale in [version(2), version(3)] {
        let retry = Arc::new(to_function((*old).clone(), 17, "predict"));
        assert_eq!(
            k.replace_config(h, retry, stale, 12 * MS),
            Err(ReplaceError::Version { current: version(3), given: stale })
        );
    }
    k.fail(in_flight);
    assert!(std::sync::Arc::ptr_eq(&k.config(h).unwrap().clone(), &old));
    assert!(
        k.drain_events()
            .iter()
            .all(|e| e.kind != ConfigEventKind::Edited)
    );
}

#[test]
fn a_hot_edit_near_expiry_is_neither_refused_nor_rearmed() {
    let mut k = Kernel::new(4);
    let mut c = text(&periodic(0, 1000), "one");
    c.limits.expires_at_us = Some(1500 * MS);
    let h = reg(&mut k, 0, c);
    let in_flight = k.trigger(h, Event::Timer, 0, || true).unwrap();
    // The next slot (1000 ms) is already behind the clock and before the
    // expiry: editing the prompt is neither `never fires` nor a re-arm.
    let mut next = TriggerConfig::clone(k.config(h).unwrap());
    next.input.blocks[0].text = "edited".to_string();
    assert!(k.replace_config(h, Arc::new(next), version(2), 1400 * MS).is_ok());
    assert_eq!(k.next_due_us(h), Some(1000 * MS));
    k.fail(in_flight);
    let edited = k
        .drain_events()
        .into_iter()
        .filter(|e| e.kind == ConfigEventKind::Edited)
        .count();
    assert_eq!(edited, 1);
    // A scheduling leaf that can never fire is still refused.
    let mut never = TriggerConfig::clone(k.config(h).unwrap());
    never.source.first_ms = Some(2000);
    assert_eq!(
        k.replace_config(h, Arc::new(never), version(3), 1400 * MS),
        Err(ReplaceError::NeverFires)
    );
}
