use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    entries::Builtin,
    frames::{Frame, FramePool},
    roi::Roi,
    tools::{Action, Status, Submission},
    tracking::{History, Identity, IdentitySource, Method, Policy, Predictor, State, Tracker},
    triggers::{Event, Source, Target, Trigger},
    vision::{Detection, Icon},
};
use std::sync::Arc;

fn area() -> Roi {
    Roi::new(0, 0, 20, 3).unwrap()
}
fn pool() -> FramePool {
    FramePool::new(area(), 5).unwrap()
}
fn show(p: &mut FramePool, ms: u64, xs: &[usize]) -> Frame {
    p.try_publish(ms * 1000, |pixels| {
        pixels.fill(0);
        for &x in xs {
            pixels[(20 + x) * 4..][..4].fill(77);
        }
        Ok(())
    })
    .unwrap()
    .unwrap();
    p.latest().unwrap()
}
fn setup() -> (Kernel, Handle) {
    let mut k = Kernel::new(2);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Program(77),
                source: Source::External,
                expires_us: 1_000_000,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    (k, h)
}
fn policy() -> Policy {
    Policy {
        speed_px_s: 300,
        max_gap_us: 40_000,
        max_age_us: 15_000,
        max_error_px: 6,
    }
}
fn start(owner: Handle, f: &Frame, key: Option<IdentitySource>) -> Tracker {
    Tracker::start(
        owner,
        Arc::new(Icon::bgra(1, 1, vec![77; 4], 0).unwrap()),
        area(),
        f,
        (4, 1),
        policy(),
        Method::LastPosition,
        key,
    )
    .unwrap()
}
fn id(generation: u64) -> Identity {
    Identity {
        namespace: 7,
        object: 3,
        generation,
    }
}
struct Guess;
impl Predictor for Guess {
    fn predict(&mut self, _: History, _: &[Detection]) -> Option<(i32, i32)> {
        Some((6, 1))
    }
}

#[test]
fn crossing_and_merge_cannot_be_overridden_by_custom_prediction() {
    let (_, h) = setup();
    for positions in [&[5, 7][..], &[6][..]] {
        let mut p = pool();
        let mut t = Tracker::start(
            h,
            Arc::new(Icon::bgra(1, 1, vec![77; 4], 0).unwrap()),
            area(),
            &show(&mut p, 0, &[4, 8]),
            (4, 1),
            policy(),
            Guess,
            None,
        )
        .unwrap();
        assert_eq!(t.observe(&show(&mut p, 10, positions)), State::Ambiguous);
        assert_eq!(t.observe(&show(&mut p, 20, &[7])), State::Ambiguous);
    }
}
#[test]
fn latest_pair_distinguishes_missed_reads_from_missing_measurements() {
    let (_, h) = setup();
    let mut p = pool();
    let mut t = start(
        h,
        &show(&mut p, 0, &[4]),
        Some(Arc::new(|_, _| Some(id(1)))),
    );
    assert!(t.forecast_latest_pair(0, 5_000).is_none());
    assert_eq!(t.observe(&show(&mut p, 10, &[6])), State::Visible);
    let first = t.forecast_latest_pair(15_000, 20_000).unwrap();
    assert_eq!(first.measured, (6, 1));
    assert_eq!(first.predicted, (8, 1));
    assert_eq!(first.residual_px, None);
    // The latest fix is still visible when the earlier one expires.
    assert_eq!(t.reference().position(15_001), Some((6, 1)));
    assert!(t.forecast_latest_pair(15_001, 20_000).is_none());

    assert_eq!(t.observe(&show(&mut p, 16, &[])), State::Occluded);
    assert!(t.forecast_latest_pair(16_000, 19_000).is_none());
    assert_eq!(t.observe(&show(&mut p, 20, &[7])), State::Visible);
    assert!(t.forecast_latest_pair(20_000, 24_000).is_none());
    assert_eq!(t.observe(&show(&mut p, 25, &[6])), State::Visible);
    assert_eq!(
        t.forecast_latest_pair(25_000, 30_000).unwrap().predicted,
        (5, 1)
    );

    drop(show(&mut p, 27, &[7]));
    assert_eq!(t.observe(&show(&mut p, 30, &[7])), State::Visible);
    assert!(t.forecast_latest_pair(30_000, 35_000).is_none());
    assert_eq!(t.observe(&show(&mut p, 35, &[8])), State::Visible);
    assert!(t.forecast_latest_pair(35_000, 35_000).is_none());
    assert!(t.forecast_latest_pair(35_000, 50_001).is_none());
    assert_eq!(
        t.forecast_latest_pair(35_000, 40_000).unwrap().predicted,
        (9, 1)
    );
}

#[test]
fn no_visual_rebind_after_occlusion_or_skipped_frame() {
    let (_, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[4, 17]);
    let mut t = start(h, &first, None);
    let mut delayed = start(h, &first, None);
    assert_eq!(t.observe(&show(&mut p, 10, &[17])), State::Occluded);
    assert_eq!(t.observe(&first), State::Occluded);
    let next = show(&mut p, 20, &[4, 17]);
    assert_eq!(t.observe(&next), State::Ambiguous);
    assert_eq!(delayed.observe(&next), State::Ambiguous);
}
#[test]
fn generation_duplicates_timeout_and_pool_are_checked() {
    let (_, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[4]);
    let key: IdentitySource = Arc::new(|_, _| Some(id(1)));
    let mut duplicate = start(h, &first, Some(key.clone()));
    let mut reused = start(h, &first, Some(Arc::new(|f, _| Some(id(f.sequence())))));
    let mut expired = start(h, &first, Some(key.clone()));
    let mut changed = start(h, &first, Some(key));
    let next = show(&mut p, 10, &[4, 5]);
    assert_eq!(duplicate.observe(&next), State::Ambiguous);
    assert_eq!(reused.observe(&next), State::Occluded);
    assert_eq!(expired.observe(&show(&mut p, 41, &[4])), State::Lost);
    assert_eq!(changed.observe(&show(&mut pool(), 1, &[4])), State::Lost);
}
#[test]
fn same_identity_can_resume_but_pending_click_does_not() {
    let (mut k, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[4, 8]);
    let mut t = start(
        h,
        &first,
        Some(Arc::new(|f, r| {
            let x = r.desktop(0, 0)?.0;
            Some(id(
                if (f.sequence() == 1 && x == 4) || (f.sequence() == 3 && x == 8) {
                    1
                } else {
                    2
                },
            ))
        })),
    );
    let r = t.reference();
    let turn = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    let latest = Arc::new(std::sync::OnceLock::<Frame>::new());
    let read = latest.clone();
    let old = k
        .program_track_click(turn, &r, 0, move || read.get().cloned())
        .unwrap();
    assert_eq!(t.observe(&show(&mut p, 10, &[6])), State::Occluded);
    let now = show(&mut p, 20, &[4, 8]);
    assert_eq!(t.observe(&now), State::Visible);
    latest.set(now.clone()).unwrap();
    k.dispatch_next(|| 20_000, |_, _, _| panic!()).unwrap();
    assert_eq!(
        k.collect_program(old, Decision::Renew).unwrap().0,
        Status::ConditionFailed
    );
    let turn = k.trigger(h, Event::External, 20_000, || panic!()).unwrap();
    let new = k
        .program_track_click(turn, &r, 20_000, move || Some(now.clone()))
        .unwrap();
    k.dispatch_next(
        || 20_001,
        |_, job, _| {
            assert!(matches!(job.action, Action::Click { x: 8, y: 1 }));
            Submission::Complete
        },
    )
    .unwrap();
    assert_eq!(
        k.collect_program(new, Decision::Renew).unwrap().0,
        Status::Success
    );
}
#[test]
fn guard_and_device_see_fresh_measured_position_and_recheck_before_effect() {
    for (i, expected) in [
        Status::Success,
        Status::ConditionFailed,
        Status::Denied,
        Status::ConditionFailed,
    ]
    .into_iter()
    .enumerate()
    {
        let (mut k, h) = setup();
        assert!(k.set_guard(h, Builtin::Click, |action, permit| {
            assert!(matches!(action, Action::Click { x: 6, y: 1 }));
            permit.submit();
        }));
        let mut p = pool();
        let mut t = start(h, &show(&mut p, 0, &[4, 17]), None);
        let turn = k.trigger(h, Event::External, 0, || panic!()).unwrap();
        let next = show(&mut p, 10, &[6, 16]);
        let latest = if i == 1 {
            show(&mut p, 11, &[6, 16])
        } else {
            next.clone()
        };
        let stream = k
            .program_track_click(turn, &t.reference(), 0, move || Some(latest.clone()))
            .unwrap();
        assert!(k.next_job(0).unwrap().is_none());
        assert_eq!(t.observe(&next), State::Visible);
        if i == 2 {
            assert!(k.revoke(None, h, Rights::VIEW, |_, _, _| true));
        }
        if i == 3 {
            drop(t);
        }
        k.dispatch_next(
            || 11_000,
            |_, job, _| {
                assert_eq!(expected, Status::Success);
                assert!(matches!(job.action, Action::Click { x: 6, y: 1 }));
                Submission::Complete
            },
        )
        .unwrap();
        assert_eq!(
            k.collect_program(stream, Decision::Renew).unwrap().0,
            expected
        );
    }
}

#[test]
fn guard_cannot_authorize_an_observation_that_changed_during_review() {
    let (mut k, h) = setup();
    let mut p = pool();
    let first = show(&mut p, 0, &[4]);
    let t = start(h, &first, None);
    let r = t.reference();
    let latest = show(&mut p, 10, &[6]);
    let review = latest.clone();
    let worker = std::sync::Mutex::new(t);
    assert!(k.set_guard(h, Builtin::Click, move |action, permit| {
        assert!(matches!(action, Action::Click { x: 4, y: 1 }));
        assert_eq!(worker.lock().unwrap().observe(&review), State::Visible);
        assert!(!permit.submit());
    }));
    let turn = k.trigger(h, Event::External, 0, || panic!()).unwrap();
    let s = k
        .program_track_click(turn, &r, 0, move || Some(latest.clone()))
        .unwrap();
    k.dispatch_next(|| 10_000, |_, _, _| panic!()).unwrap();
    assert_eq!(
        k.collect_program(s, Decision::Renew).unwrap().0,
        Status::ConditionFailed
    );
}

#[test]
fn published_macro_selects_a_named_program_with_fixed_policy() {
    use hyperreactor_kernel::{
        entries::{Access, Entry},
        inference::Protocol,
        programs::{Invocation, Limits, Policy as Scheduling},
        prompt::{Block, CachePoint},
    };
    let mut k = Kernel::new(3);
    let rights = Rights::FIRE | Rights::VIEW | Rights::RUN | Rights::RENEW;
    assert!(k.install_program(
        3,
        Limits {
            rights,
            default: Scheduling::Ordered,
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 4.try_into().unwrap()
        }
    ));
    let entry = Entry {
        access: Access::Exclusive,
        default: Scheduling::Ordered,
        rights,
    };
    let stationary = k.export(3, "last_position", entry).unwrap();
    let moving = k.export(3, "constant_velocity", entry).unwrap();
    let config = |source, target| Trigger {
        source,
        target,
        expires_us: 1_000_000,
        max_fires: 10.try_into().unwrap(),
        policy: None,
    };
    let a = k
        .register_trigger(0, rights, config(Source::Signal, stationary))
        .unwrap();
    let b = k
        .register_trigger(1, rights, config(Source::Signal, moving))
        .unwrap();
    let actor = k
        .register_executor(
            2,
            config(Source::External, Target::Llm),
            CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap(),
            vec![Block::Text("select".into())],
            vec![("still".into(), a), ("move".into(), b)],
        )
        .unwrap();
    assert!(k.set_call_grant(actor, stationary, true));
    assert!(k.set_call_grant(actor, moving, true));
    for (i, op, expected) in [(0, "still", State::Occluded), (1, "move", State::Visible)] {
        let now = i * 40_000;
        let mut caller = k.trigger(actor, Event::External, now, || true).unwrap();
        assert!(
            k.run_macro(
                &mut caller,
                r#"{"op":"move","speed_px_s":9999}"#,
                now,
                |_, _| true,
                || panic!()
            )
            .is_none()
        );
        let child = k
            .run_macro(
                &mut caller,
                &serde_json::json!({"op":op}).to_string(),
                now,
                |_, _| true,
                || panic!(),
            )
            .unwrap();
        k.finish(caller, Decision::Renew);
        k.enqueue_program(Invocation {
            turn: child,
            event: now,
        })
        .unwrap();
        let turn = k.next_program(3, now, |_| panic!()).unwrap().turn;
        let method: Method =
            serde_json::from_value(k.entry_name(turn.target()).unwrap().into()).unwrap();
        let mut p = pool();
        show(&mut p, now / 1000, &[4]);
        let first = k.view_latest(&turn, &p).unwrap();
        let mut t = Tracker::start(
            turn.source(),
            Arc::new(Icon::bgra(1, 1, vec![77; 4], 0).unwrap()),
            area(),
            &first,
            (4, 1),
            Policy {
                max_error_px: 1,
                ..policy()
            },
            method,
            None,
        )
        .unwrap();
        assert_eq!(
            t.observe(&show(&mut p, now / 1000 + 10, &[5])),
            State::Visible
        );
        assert_eq!(t.observe(&show(&mut p, now / 1000 + 30, &[7])), expected);
        k.finish(turn, Decision::Renew);
    }
}
