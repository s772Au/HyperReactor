use hyperreactor_kernel::{Decision, Kernel, Rights, entries::Builtin, tools::*, triggers::*};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
const CLICK: &[u8] = br#"{"action":{"click":{"x":1,"y":2}}}"#;

#[test]
fn validates_only_after_wait_and_does_not_count_a_veto_as_an_action() {
    let mut k = Kernel::new(2);
    let busy = k.register(0, Rights::ALL).unwrap();
    let holder = k
        .local_signal(
            busy,
            Action::Move {
                x: 0,
                y: 0,
                restore: false,
            },
            0,
        )
        .unwrap();
    let first = k.next_job(0).unwrap().unwrap();
    let h = k.register(1, Rights::ALL).unwrap();
    let visible = Arc::new(AtomicBool::new(true));
    let checks = Arc::new(AtomicUsize::new(0));
    let (flag, count) = (visible.clone(), checks.clone());
    assert!(k.set_guard(h, Builtin::Click, move |action, permit| {
        count.fetch_add(1, SeqCst);
        assert!(matches!(action, Action::Click { x: 1, y: 2 }));
        if flag.load(SeqCst) {
            assert!(permit.submit());
        }
    }));
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 1).unwrap();
    k.tool_chunk(s, 1, CLICK, true, 2).unwrap();
    k.tool_chunk(
        s,
        2,
        br#"{"after":[1],"action":{"speak":{"text":"clicked"}}}"#,
        true,
        2,
    )
    .unwrap();
    assert!(k.dispatch_next(|| 3, |_, _, _| panic!()).unwrap().is_none());
    assert_eq!(checks.load(SeqCst), 0);
    visible.store(false, SeqCst);
    k.job_done(first.ticket, true, 4).unwrap();
    k.collect_local(holder).unwrap();
    assert!(k.next_job(5).unwrap().is_none());
    let (_, state) = k.dispatch_next(|| 6, |_, _, _| panic!()).unwrap().unwrap();
    assert_eq!(state, Status::ConditionFailed);
    assert_eq!(checks.load(SeqCst), 1);
    assert_eq!(k.first_action_us(s), None);
    assert!(k.dispatch_next(|| 7, |_, _, _| panic!()).unwrap().is_none());
    assert_eq!(k.status(s, 2), Some(Status::Skipped));
    visible.store(true, SeqCst);
    k.tool_chunk(s, 3, CLICK, true, 8).unwrap();
    let mut clock = 8;
    let (_, state) = k
        .dispatch_next(
            || {
                clock += 1;
                clock
            },
            |kernel, job, now| {
                assert_eq!(job.ticket.id(), 3);
                assert_eq!(now, 10);
                assert!(kernel.valid_job_at(job.ticket, now));
                Submission::Complete
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(state, Status::Success);
    assert_eq!(k.first_action_us(s), Some(9));
    assert_eq!(checks.load(SeqCst), 2);
}

fn program(k: &mut Kernel) -> hyperreactor_kernel::Handle {
    k.register_trigger(
        0,
        Rights::ALL,
        Trigger {
            source: Source::External,
            target: Target::Program(17),
            expires_us: 1000,
            max_fires: 10.try_into().unwrap(),
            policy: None,
        },
    )
    .unwrap()
}
#[test]
fn age_rechecked_at_submit_and_expired_effect_does_not_advance_watermark() {
    let mut k = Kernel::new(1);
    let h = program(&mut k);
    assert!(k.configure_freshness(
        h,
        Freshness {
            max_age_us: Some(100.try_into().unwrap()),
            skip_after_newer_success: true
        }
    ));
    let tick = Arc::new(AtomicUsize::new(99));
    let time = tick.clone();
    assert!(k.set_guard(h, Builtin::Click, move |_, permit| {
        time.store(100, SeqCst);
        assert!(!permit.submit());
    }));
    let t = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    let s = k
        .program_effect(&t, Action::Click { x: 1, y: 2 }, 10)
        .unwrap();
    let (_, status) = k
        .dispatch_next(|| tick.load(SeqCst) as u64, |_, _, _| panic!())
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::Stale);
    assert_eq!(k.collect_local(s), Ok(Status::Stale));
    k.finish(t, Decision::Renew);
}

#[test]
fn program_can_submit_inline_and_hold_until_ack_without_blocking_unrelated_effects() {
    let mut k = Kernel::new(1);
    let h = program(&mut k);
    let inside = Arc::new(AtomicBool::new(false));
    let flag = inside.clone();
    assert!(k.set_guard(h, Builtin::Click, move |_, permit| {
        flag.store(true, SeqCst);
        assert!(permit.submit());
        flag.store(false, SeqCst);
    }));
    let t = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    assert!(!k.set_guard(h, Builtin::Click, |_, _| {}));
    let click = || Action::Click { x: 1, y: 2 };
    let a = k.program_effect(&t, click(), 1).unwrap();
    let b = k.program_effect(&t, click(), 1).unwrap();
    let c = k
        .program_effect(
            &t,
            Action::Speak {
                text: "hello".into(),
            },
            1,
        )
        .unwrap();
    let (ticket, state) = k
        .dispatch_next(
            || 2,
            |_, job, _| {
                assert!(inside.load(SeqCst));
                assert_eq!(job.ticket.stream(), a);
                Submission::InFlight
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(state, Status::Running);
    assert!(!inside.load(SeqCst));
    assert_eq!(
        k.dispatch_next(
            || 3,
            |_, job, _| {
                assert_eq!(job.ticket.stream(), c);
                Submission::Complete
            }
        )
        .unwrap()
        .unwrap()
        .1,
        Status::Success
    );
    assert_eq!(k.status(b, 1), Some(Status::Waiting));
    k.job_done(ticket, true, 4).unwrap();
    assert!(k.revoke(None, h, Rights::HID, |_, _, _| true));
    assert!(k.dispatch_next(|| 5, |_, _, _| panic!()).unwrap().is_none());
    assert_eq!(k.collect_local(a), Ok(Status::Success));
    assert_eq!(k.collect_local(b), Ok(Status::Denied));
    assert_eq!(k.collect_local(c), Ok(Status::Success));
    k.finish(t, Decision::Renew);
}

#[test]
fn newer_veto_does_not_invalidate_older_click_and_adapter_failure_releases_resources() {
    let mut k = Kernel::new(1);
    let h = program(&mut k);
    k.configure_freshness(
        h,
        Freshness {
            max_age_us: None,
            skip_after_newer_success: true,
        },
    );
    let ok = Arc::new(AtomicBool::new(false));
    let flag = ok.clone();
    k.set_guard(h, Builtin::Click, move |_, permit| {
        if flag.load(SeqCst) {
            permit.submit();
        }
    });
    let old = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    let new = k.trigger(h, Event::External, 1, || panic!()).unwrap();
    let click = || Action::Click { x: 1, y: 2 };
    k.program_effect(&new, click(), 2).unwrap();
    assert_eq!(
        k.dispatch_next(|| 2, |_, _, _| panic!())
            .unwrap()
            .unwrap()
            .1,
        Status::ConditionFailed
    );
    ok.store(true, SeqCst);
    k.program_effect(&new, click(), 3).unwrap();
    assert_eq!(
        k.dispatch_next(|| 3, |_, _, _| Submission::Failed)
            .unwrap()
            .unwrap()
            .1,
        Status::Failed
    );
    k.program_effect(&old, click(), 4).unwrap();
    assert_eq!(
        k.dispatch_next(|| 4, |_, _, _| Submission::Complete)
            .unwrap()
            .unwrap()
            .1,
        Status::Success
    );
}

#[test]
fn declared_guards_fail_closed_when_missing_stale_or_manually_overridden() {
    use hyperreactor_kernel::{
        Ring,
        contract::{
            ConfigVersion, TriggerConfig,
            config::{ExternalSpec, GuardKind, GuardSpec, SourceKind},
        },
        timing::Window,
    };
    let mut k = Kernel::new(2);
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "guard".into() });
    config.limits.max_fires = Some(20);
    config.limits.expires_at_us = Some(1_000_000);
    config.validity.guards = vec![GuardSpec {
        kind: GuardKind::Builtin,
        entry: "*".into(),
        params: serde_json::from_value(serde_json::json!({ "target_visible": true })).unwrap(),
    }];
    let h = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(config), 0)
        .expect("the guarded configuration registers");
    // A legacy whole-method guard installed while drained is accepted, but it
    // can never override the declared wildcard for this method.
    assert!(k.set_guard(h, Builtin::Click, |_, permit| { permit.submit(); }));
    let fire = |k: &mut Kernel, at: u64| {
        let t = k
            .trigger(
                h,
                Event::ExternalChannel { channel: "guard".into() },
                at,
                || true,
            )
            .unwrap();
        k.open_stream(t, at).unwrap()
    };
    let s1 = fire(&mut k, 1);
    k.tool_chunk(s1, 1, CLICK, true, 2).unwrap();
    let mut adapter_calls = 0usize;
    let (_, status) = k
        .dispatch_next(|| 2, |_, _, _| {
            adapter_calls += 1;
            Submission::Complete
        })
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::ConditionFailed, "no host callback is installed");
    assert_eq!(adapter_calls, 0);
    let why = k.guard_refusal(s1, 1).expect("observable refusal");
    assert!(why.contains("declared guard for `click` is not installed"), "{why}");

    // The legacy whole-method callback installed above is still ignored.
    k.tool_chunk(s1, 2, CLICK, true, 3).unwrap();
    let (_, status) = k
        .dispatch_next(|| 3, |_, _, _| {
            adapter_calls += 1;
            Submission::Complete
        })
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::ConditionFailed);
    assert_eq!(adapter_calls, 0, "manual callback did not bypass declarations");
    k.close_stream(s1, 3).unwrap();
    let mut window = Window::new(1);
    let turn = k.collect_stream(s1, &mut window).unwrap().unwrap();
    let _ = k.finish(turn, Decision::Renew);

    // Installing the complete declaration list (every Builtin because of `*`)
    // lets the reserved action reach the adapter exactly once.
    let allow: hyperreactor_kernel::tools::GuardCallback = Arc::new(|_, permit| { permit.submit(); });
    let make_groups = |bindings: &[(Builtin, GuardSpec)]| {
        let mut groups = Vec::new();
        for method in Builtin::ALL {
            let specs: Vec<GuardSpec> = bindings
                .iter()
                .filter(|(m, _)| m == method)
                .map(|(_, spec)| spec.clone())
                .collect();
            if !specs.is_empty() {
                groups.push((*method, specs, Arc::clone(&allow)));
            }
        }
        groups
    };
    let groups = make_groups(&k.guard_bindings(h).to_vec());
    assert!(k.install_declared_guards(h, groups));
    assert!(k.declared_guards_current(h));
    let s = fire(&mut k, 4);
    k.tool_chunk(s, 1, CLICK, true, 5).unwrap();
    let (_, status) = k
        .dispatch_next(|| 5, |_, _, _| {
            adapter_calls += 1;
            Submission::Complete
        })
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::Success);
    assert_eq!(adapter_calls, 1);
    k.close_stream(s, 6).unwrap();
    let turn = k.collect_stream(s, &mut window).unwrap().unwrap();
    let _ = k.finish(turn, Decision::Renew);

    // A newer effective configuration version whose declaration list is equal
    // still needs the Host to refresh metadata before final guards may run.
    let mut next = (**k.config(h).unwrap()).clone();
    next.inference.effort = hyperreactor_kernel::contract::config::Effort::High;
    k.replace_config(h, Arc::new(next), ConfigVersion::new(2).unwrap(), 7).unwrap();
    let s2 = fire(&mut k, 8);
    k.tool_chunk(s2, 1, CLICK, true, 9).unwrap();
    let (_, status) = k
        .dispatch_next(|| 9, |_, _, _| {
            adapter_calls += 1;
            Submission::Complete
        })
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::ConditionFailed, "stale installation is fail-closed");
    assert_eq!(adapter_calls, 1, "the stale guard never called the adapter");
    let why = k.guard_refusal(s2, 1).expect("stale refusal reason");
    assert!(why.contains("version mismatch"), "{why}");
    assert!(why.contains("configuration version 1") && why.contains("version 2"), "{why}");
    assert!(k.next_job(9).unwrap().is_none(), "legacy pull path cannot bypass declarations");

    // Refreshing the same declaration list for version 2 is allowed while the
    // new round is active and restores the final check.
    let refreshed = make_groups(&k.guard_bindings(h).to_vec());
    assert!(k.install_declared_guards(h, refreshed));
    assert!(k.declared_guards_current(h));
    k.tool_chunk(s2, 2, CLICK, true, 10).unwrap();
    let (_, status) = k
        .dispatch_next(|| 10, |_, _, _| {
            adapter_calls += 1;
            Submission::Complete
        })
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::Success);
    assert_eq!(adapter_calls, 2);
}
