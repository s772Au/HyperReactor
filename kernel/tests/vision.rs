use hyperreactor_kernel::{
    frames::FramePool,
    roi::Roi,
    vision::{Icon, Match},
};
#[test]
fn unique_icon_requires_current_pixels_and_unambiguous_region() {
    let bounds = Roi::new(-100, 21, 10, 6).unwrap();
    let mut pool = FramePool::new(bounds, 3).unwrap();
    let pattern = [
        90, 100, 110, 0, 120, 130, 140, 0, 170, 180, 190, 0, 210, 220, 230, 0,
    ];
    let icon = Icon::bgra(2, 2, pattern.to_vec(), 2).unwrap();
    let publish = |p: &mut FramePool, now, locations: &[usize]| {
        p.try_publish(now, |data| {
            data.fill(0);
            for &x in locations {
                let i = (30 + x) * 4;
                data[i..i + 8].copy_from_slice(&pattern[..8]);
                data[i + 40..i + 48].copy_from_slice(&pattern[8..]);
                data[i] += 1;
                data[i + 3] = 255;
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
        p.latest().unwrap()
    };
    let frame = publish(&mut pool, 10, &[7]);
    let Match::Unique(hit) = icon.locate(&frame, bounds).unwrap() else {
        panic!()
    };
    assert_eq!(hit.center(), (-92, 25));
    assert_eq!(
        icon.locate(&frame, Roi::new(-100, 21, 8, 6).unwrap()),
        Some(Match::Missing)
    );
    assert_eq!(icon.locate(&frame, Roi::new(-101, 21, 9, 6).unwrap()), None);
    assert_eq!(icon.recheck(hit, &frame, 11, 3), Some(hit.center()));
    assert!(icon.recheck(hit, &frame, 14, 3).is_none());
    let next = publish(&mut pool, 12, &[1, 7]);
    assert_eq!(icon.locate(&next, bounds), Some(Match::Ambiguous));
    let moved = publish(&mut pool, 13, &[2]);
    assert!(icon.recheck(hit, &moved, 13, 5).is_none());
}

#[test]
fn macro_to_local_detection_rechecks_after_reservation() {
    use hyperreactor_kernel::{
        Decision, Kernel, Rights,
        entries::{Access, Entry},
        inference::Protocol,
        programs::{Invocation, Limits, Policy},
        prompt::{Block, CachePoint},
        tools::{Action, Status, Submission},
        triggers::*,
    };
    use std::sync::Arc;
    let mut k = Kernel::new(2);
    let rights = Rights::FIRE | Rights::RUN | Rights::VIEW | Rights::HID | Rights::RENEW;
    assert!(k.install_program(
        3,
        Limits {
            rights,
            default: Policy::Ordered,
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 4.try_into().unwrap()
        }
    ));
    let method = k
        .export(
            3,
            "select_car",
            Entry {
                access: Access::Exclusive,
                default: Policy::Ordered,
                rights,
            },
        )
        .unwrap();
    let config = |source, target| Trigger {
        source,
        target,
        expires_us: 10000,
        max_fires: 10.try_into().unwrap(),
        policy: None,
    };
    let to = k
        .register_trigger(0, rights, config(Source::Signal, method))
        .unwrap();
    let root = CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap();
    let actor = k
        .register_executor(
            1,
            config(Source::External, Target::Llm),
            root,
            vec![Block::Text("select".into())],
            vec![("car".into(), to)],
        )
        .unwrap();
    assert!(k.set_call_grant(actor, method, true));
    let roi = Roi::new(40, 50, 8, 6).unwrap();
    let mut pool = FramePool::new(roi, 3).unwrap();
    let mut other = FramePool::new(roi, 3).unwrap();
    let icon = Arc::new(Icon::bgra(2, 2, vec![77; 16], 0).unwrap());
    let publish = |pool: &mut FramePool, n, visible| {
        pool.try_publish(n, |data| {
            data.fill(0);
            if visible {
                data[72..80].fill(77);
                data[104..112].fill(77)
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
    };
    for (i, expected) in [
        Status::Success,
        Status::ConditionFailed,
        Status::ConditionFailed,
        Status::Stale,
        Status::Denied,
    ]
    .into_iter()
    .enumerate()
    {
        let now = 100 * i as u64;
        let mut caller = k.trigger(actor, Event::External, now, || true).unwrap();
        let child = k
            .run_macro(
                &mut caller,
                r#"{"op":"car"}"#,
                now,
                |_, _| true,
                || panic!(),
            )
            .unwrap();
        k.finish(caller, Decision::Silent);
        k.enqueue_program(Invocation {
            turn: child,
            event: now,
        })
        .unwrap();
        let t = k.next_program(3, now, |_| panic!()).unwrap().turn;
        publish(&mut pool, now, true);
        let frame = k.view_latest(&t, &pool).unwrap();
        let target = icon.target(&frame, roi, 10).unwrap();
        let latest = if i == 2 {
            for _ in 0..10 {
                publish(&mut other, now + 1, true);
            }
            other.latest().unwrap()
        } else {
            publish(&mut pool, now + 1, i != 1);
            pool.latest().unwrap()
        };
        let stream = k
            .program_icon_click(t, target, now, move || Some(latest.clone()))
            .unwrap();
        assert!(k.next_job(now).unwrap().is_none());
        if i == 4 {
            assert!(k.revoke(None, to, Rights::VIEW, |_, _, _| true));
        }
        k.dispatch_next(
            || now + if i == 3 { 11 } else { 2 },
            |_, job, _| {
                assert_eq!(expected, Status::Success);
                assert!(matches!(job.action, Action::Click { x: 43, y: 53 }));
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
