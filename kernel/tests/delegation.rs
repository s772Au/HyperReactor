use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights, Turn,
    entries::{Access, Entry},
    frames::FramePool,
    programs::*,
    roi::Roi,
    signals::Poll,
    triggers::*,
};
use serde_json::json;

fn setup() -> (Kernel, Turn, Handle, FramePool) {
    let mut k = Kernel::new(2);
    let mut pool = FramePool::new(Roi::new(0, 0, 2, 2).unwrap(), 2).unwrap();
    pool.try_publish(1, |b| {
        b.fill(12);
        Ok(())
    })
    .unwrap();
    let mut handles = Vec::new();
    for id in [17, 18] {
        let mut rights = Rights::RUN | Rights::FIRE | Rights::SIGNAL | Rights::RENEW;
        if id == 17 {
            rights = rights | Rights::VIEW | Rights::DELEGATE_FRAME;
        }
        let limits = Limits {
            rights,
            concurrency: 3.try_into().unwrap(),
            pending_per_trigger: 3.try_into().unwrap(),
            default: Policy::Parallel,
        };
        assert!(k.install_program(id, limits));
        let target = k
            .export(
                id,
                "read",
                Entry {
                    rights,
                    access: Access::Concurrent(limits.concurrency),
                    default: Policy::Parallel,
                },
            )
            .unwrap();
        let h = k
            .register_trigger(
                handles.len(),
                rights,
                Trigger {
                    target,
                    source: if id == 17 {
                        Source::External
                    } else {
                        Source::Signal
                    },
                    policy: None,
                    expires_us: 100,
                    max_fires: 8.try_into().unwrap(),
                },
            )
            .unwrap();
        handles.push(h);
    }
    assert!(k.set_call_grant(handles[0], k.target(handles[1]).unwrap(), true));
    let turn = k
        .trigger(handles[0], Event::External, 0, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 0 }).unwrap();
    let a = k.next_program(17, 0, |_| panic!()).unwrap().turn;
    (k, a, handles[1], pool)
}

#[test]
fn only_the_selected_frame_and_invocation() {
    let (mut k, a, h, mut pool) = setup();
    let r = k.frame_ref(&a, &pool).unwrap();
    pool.try_publish(2, |b| {
        b.fill(24);
        Ok(())
    })
    .unwrap();
    let (turn, reply) = k
        .call(&a, h, (json!(7), r), 1, |_, _| true, || panic!())
        .unwrap();
    assert!(k.received_frame(&turn).is_none());
    k.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    let mut b = k.next_program(18, 1, |_| panic!()).unwrap().turn;
    assert_eq!(b.arguments(), Some(&json!(7)));
    assert_eq!(k.received_frame(&b).unwrap().bytes(), &[12; 16]);
    assert!(k.view_latest(&b, &pool).is_none());
    assert!(k.frame_ref(&b, &pool).is_none());
    let (turn, _) = k
        .call(&a, h, json!({"frame":1}), 2, |_, _| true, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 2 }).unwrap();
    let other = k.next_program(18, 2, |_| panic!()).unwrap().turn;
    assert!(k.received_frame(&other).is_none());
    assert!(k.reply(&mut b, json!(12)));
    k.finish(b, Decision::Renew);
    assert_eq!(reply.poll(&k, &a), Poll::Returned(json!(12)));
    assert_eq!(
        pool.try_publish(3, |b| {
            b.fill(3);
            Ok(())
        })
        .unwrap(),
        Some(3)
    );
    k.finish(other, Decision::Renew);
    k.finish(a, Decision::Renew);
}

#[test]
fn cascade_fences_pending_active_and_reply_without_revoking_other_authority() {
    for right in [
        Rights::VIEW,
        Rights::DELEGATE_FRAME,
        Rights::RUN,
        Rights::SIGNAL,
    ] {
        let (mut k, a, h, pool) = setup();
        let unsent = k.frame_ref(&a, &pool).unwrap();
        let mut replies = Vec::new();
        for event in 0..2 {
            let r = k.frame_ref(&a, &pool).unwrap();
            let (turn, reply) = k
                .call(&a, h, (json!(null), r), 1, |_, _| true, || panic!())
                .unwrap();
            k.enqueue_program(Invocation { turn, event }).unwrap();
            replies.push(reply);
        }
        let mut b = k.next_program(18, 1, |_| panic!()).unwrap().turn;
        let token = b.cancellation().unwrap();
        assert!(!token.cancelled());
        assert!(k.revoke(None, a.source(), right, |_, _, _| true));
        assert!(token.cancelled());
        assert!(k.received_frame(&b).is_none());
        assert!(!k.reply(&mut b, json!(0)));
        let mut cancelled = vec![];
        assert!(k.next_program(18, 2, |e| cancelled.push(e)).is_none());
        assert_eq!(cancelled, [1]);
        assert!(
            k.call(&a, h, (json!(null), unsent), 2, |_, _| true, || panic!())
                .is_none()
        );
        assert!(replies.iter().all(|r| r.poll(&k, &a) == Poll::Cancelled));
        assert!(k.permits(h, Rights::RUN | Rights::SIGNAL));
        if right == Rights::DELEGATE_FRAME {
            assert!(k.view_latest(&a, &pool).is_some());
        }
        k.finish(b, Decision::Renew);
        k.finish(a, Decision::Renew);
    }
}

#[test]
fn invocation_binding_and_route_revocation() {
    let (mut k, a, h, pool) = setup();
    let turn = k
        .trigger(a.source(), Event::External, 1, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    let other = k.next_program(17, 1, |_| panic!()).unwrap().turn;
    let r = k.frame_ref(&a, &pool).unwrap();
    assert!(
        k.call(&other, h, (json!(0), r), 1, |_, _| true, || panic!())
            .is_none()
    );
    let r = k.frame_ref(&a, &pool).unwrap();
    assert!(
        k.call(&a, h, (json!(0), r), 1, |_, _| false, || panic!())
            .is_none()
    );
    let r = k.frame_ref(&a, &pool).unwrap();
    let (turn, _) = k
        .call(&a, h, (json!(0), r), 1, |_, _| true, || panic!())
        .unwrap();
    let target = k.target(h).unwrap();
    let token = turn.cancellation().unwrap();
    assert!(k.set_call_grant(a.source(), target, false));
    assert!(k.set_call_grant(a.source(), target, true));
    assert!(turn.cancelled());
    assert!(token.cancelled());
    k.fail(turn);
    k.finish(other, Decision::Renew);
    k.finish(a, Decision::Renew);
}

#[test]
fn source_retirement_never_revives_an_old_call() {
    let (mut k, a, h, pool) = setup();
    let r = k.frame_ref(&a, &pool).unwrap();
    let (turn, _) = k
        .call(&a, h, (json!(0), r), 1, |_, _| true, || panic!())
        .unwrap();
    assert!(k.revoke(None, a.source(), Rights::FIRE, |_, _, _| true));
    assert!(turn.cancelled()); // retiring the caller fences the call it issued
    k.finish(a, Decision::Renew);
    assert!(k.register(0, Rights::ALL).is_some());
    assert!(turn.cancelled());
    k.fail(turn);
}

#[test]
fn no_delegation_by_default_and_no_cross_call_effect() {
    let (mut k, a, h, pool) = setup();
    let (turn, _) = k
        .call(&a, h, json!(null), 1, |_, _| true, || panic!())
        .unwrap();
    assert!(k.revoke(None, a.source(), Rights::DELEGATE_FRAME, |_, _, _| true));
    assert!(k.frame_ref(&a, &pool).is_none());
    assert!(k.view_latest(&a, &pool).is_some());
    assert!(!turn.cancelled());
    k.fail(turn);
    k.finish(a, Decision::Renew);
}

#[test]
fn shared_roi_with_independent_authorization_and_early_source_release() {
    let (mut k, a, h, mut pool) = setup();
    let roi = Roi::new(1, 0, 1, 2).unwrap();
    assert!(
        k.frame_ref(&a, &pool)
            .unwrap()
            .restrict(Roi::new(1, 1, 2, 2).unwrap())
            .is_none()
    );
    let mut runs = Vec::new();
    let mut crops = Vec::new();
    for event in 0..2 {
        let r = k.frame_ref(&a, &pool).unwrap().restrict(roi).unwrap();
        let (mut turn, _) = k
            .call(&a, h, (json!(null), r), 1, |_, _| true, || panic!())
            .unwrap();
        assert!(k.received_roi(&mut turn).is_err());
        k.enqueue_program(Invocation { turn, event }).unwrap();
        let mut b = k.next_program(18, 1, |_| panic!()).unwrap().turn;
        assert!(k.received_frame(&b).is_none());
        assert_eq!(
            k.received_rows(&b).unwrap().next().unwrap().as_ptr(),
            pool.latest().unwrap().bytes()[4..].as_ptr()
        );
        let crop = k.received_roi(&mut b).unwrap();
        assert_eq!(crop.bytes(), &[12; 8]);
        assert!(k.received_frame(&b).is_none());
        crops.push(crop);
        runs.push(b);
    }
    assert_eq!(crops[0].bytes().as_ptr(), crops[1].bytes().as_ptr());
    for n in 2..=3 {
        assert_eq!(
            pool.try_publish(n, |b| {
                b.fill(0);
                Ok(())
            })
            .unwrap(),
            Some(n)
        );
    }
    assert!(k.revoke(None, a.source(), Rights::VIEW, |_, _, _| true));
    for mut b in runs {
        assert!(k.received_roi(&mut b).is_err());
        assert!(k.received_rows(&b).is_none());
        k.fail(b);
    }
    k.finish(a, Decision::Renew);
}

/// P17 (VIEW + delegate) → P18 (one frame, one ROI, delegate, no VIEW) →
/// P19 (roi-trigger, delegate received, no VIEW).
fn chain_setup() -> (Kernel, Turn, Handle, Handle, Handle, FramePool) {
    let mut k = Kernel::new(3);
    let mut pool = FramePool::new(Roi::new(0, 0, 2, 2).unwrap(), 2).unwrap();
    pool.try_publish(1, |b| {
        b.fill(12);
        Ok(())
    })
    .unwrap();
    let base = Rights::RUN | Rights::FIRE | Rights::SIGNAL | Rights::RENEW;
    let mut handles = Vec::new();
    for (index, id) in [17u64, 18, 19].into_iter().enumerate() {
        let rights = match id {
            17 => base | Rights::VIEW | Rights::DELEGATE_FRAME,
            18 => base | Rights::DELEGATE_FRAME,
            _ => base,
        };
        let limits = Limits {
            rights,
            concurrency: 3.try_into().unwrap(),
            pending_per_trigger: 3.try_into().unwrap(),
            default: Policy::Parallel,
        };
        assert!(k.install_program(id, limits));
        let handle = if id == 19 {
            k.register_roi_trigger(
                index,
                rights,
                Trigger {
                    target: Target::Program(19),
                    source: Source::Signal,
                    policy: None,
                    expires_us: 100,
                    max_fires: 8.try_into().unwrap(),
                },
                Roi::new(0, 0, 1, 1).unwrap(),
            )
            .unwrap()
        } else {
            let target = k
                .export(
                    id,
                    "read",
                    Entry {
                        rights,
                        access: Access::Concurrent(limits.concurrency),
                        default: Policy::Parallel,
                    },
                )
                .unwrap();
            k.register_trigger(
                index,
                rights,
                Trigger {
                    target,
                    source: if id == 17 {
                        Source::External
                    } else {
                        Source::Signal
                    },
                    policy: None,
                    expires_us: 100,
                    max_fires: 8.try_into().unwrap(),
                },
            )
            .unwrap()
        };
        handles.push(handle);
    }
    assert!(k.set_call_grant(handles[0], k.target(handles[1]).unwrap(), true));
    let a = k
        .trigger(handles[0], Event::External, 0, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn: a, event: 0 }).unwrap();
    let a = k.next_program(17, 0, |_| panic!()).unwrap().turn;
    (k, a, handles[0], handles[1], handles[2], pool)
}

/// P17 pins frame 1 and restricts it to 1×2 before calling P18.
fn call_p18(k: &mut Kernel, a: &Turn, h18: Handle, pool: &FramePool) -> Turn {
    let r = k
        .frame_ref(a, pool)
        .unwrap()
        .restrict(Roi::new(0, 0, 1, 2).unwrap())
        .unwrap();
    let (turn, _) = k
        .call(a, h18, (json!({"n": 1}), r), 1, |_, _| true, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    k.next_program(18, 1, |_| panic!()).unwrap().turn
}

#[test]
fn received_delegation_redelegates_once_without_view_and_narrows_only() {
    let (mut k, a, _h17, h18, h19, mut pool) = chain_setup();
    let mut b = call_p18(&mut k, &a, h18, &pool);
    // P18 got one frame and the 1×2 region only, and has no VIEW.
    assert_eq!(k.received_roi(&mut b).unwrap().bytes(), &[12; 8]);
    assert!(!k.permits(b.source(), Rights::VIEW));
    assert!(k.view_latest(&b, &pool).is_none());
    assert!(k.frame_ref(&b, &pool).is_none());

    // The delegated reference can never widen to the parent frame.
    assert!(
        k.delegate_received(&mut b, Some(Roi::new(0, 0, 2, 2).unwrap()))
            .is_none()
    );
    assert!(k.received_rows(&b).is_some(), "a refused widening consumed nothing");
    // Legal re-delegation: no region means the same 1×2, then the receipt is consumed.
    let delegated = k.delegate_received(&mut b, None).unwrap();
    assert!(k.delegate_received(&mut b, None).is_none(), "one receipt, one re-delegation");
    assert!(k.received_roi(&mut b).is_err(), "the receipt was handed on");
    assert!(
        k.delegate_received(&mut b, Some(Roi::new(0, 0, 1, 1).unwrap()))
            .is_none()
    );

    let (turn, _) = k
        .call(
            &b,
            h19,
            (json!({"n": 2}), delegated),
            2,
            |_, _| true,
            || panic!(),
        )
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 2 }).unwrap();
    let mut c = k.next_program(19, 2, |_| panic!()).unwrap().turn;
    assert!(!k.permits(c.source(), Rights::VIEW));
    assert!(k.view_latest(&c, &pool).is_none());
    assert!(k.frame_ref(&c, &pool).is_none());

    // A newer frame published after the delegation does not replace the pinned one.
    pool.try_publish(2, |b| {
        b.fill(99);
        Ok(())
    })
    .unwrap();
    let crop = k.received_roi(&mut c).unwrap();
    assert_eq!(crop.bounds(), Roi::new(0, 0, 1, 1).unwrap());
    assert_eq!(crop.bytes(), &[12; 4], "P19 reads its ROI of the pinned frame, not frame 2");
    assert!(k.received_frame(&c).is_none(), "a restricted reference never yields the parent frame");
    let rows: Vec<u8> = k.received_rows(&c).unwrap().flatten().copied().collect();
    assert_eq!(rows, vec![12; 4], "rows stay confined to the narrowed ROI");
    k.reply(&mut c, json!("ok"));
    k.finish(c, Decision::Renew);
    k.finish(b, Decision::Renew);
    k.finish(a, Decision::Renew);
}

#[test]
fn redelegation_requires_delegate_frame_and_cannot_expand_its_region() {
    let (mut k, a, _h17, h18, _h19, pool) = chain_setup();
    let mut b = call_p18(&mut k, &a, h18, &pool);
    assert!(k.delegate_received(&mut b, Some(Roi::new(0, 0, 2, 2).unwrap())).is_none());
    assert!(k.revoke(None, b.source(), Rights::DELEGATE_FRAME, |_, _, _| true));
    assert!(k.delegate_received(&mut b, None).is_none(), "without DELEGATE_FRAME no hand-on");
    assert!(k.received_rows(&b).is_some(), "the refused hand-on keeps its own read");
    k.finish(b, Decision::Renew);
    k.finish(a, Decision::Renew);
}

#[test]
fn upstream_revocation_fences_redelegated_pending_active_and_cached_tiles() {
    for right in [Rights::VIEW, Rights::DELEGATE_FRAME, Rights::SIGNAL] {
        // Pending P19: queued behind P18, upstream loses the right.
        let (mut k, a, _h17, h18, h19, pool) = chain_setup();
        let mut b = call_p18(&mut k, &a, h18, &pool);
        let delegated = k.delegate_received(&mut b, None).unwrap();
        let (turn, _) = k.call(&b, h19, (json!({"n": 2}), delegated), 2, |_, _| true, || panic!()).unwrap();
        k.enqueue_program(Invocation { turn, event: 2 }).unwrap();
        assert!(k.revoke(None, a.source(), right, |_, _, _| true));
        assert!(b.cancelled(), "the downstream P18 turn is fenced");
        assert!(k.received_roi(&mut b).is_err());
        let mut stale = vec![];
        assert!(
            k.next_program(19, 2, |event| stale.push(event)).is_none(),
            "the queued P19 receipt never starts"
        );
        assert_eq!(stale, [2]);
        k.finish(b, Decision::Renew);
        k.finish(a, Decision::Renew);

        // Active P19 with its tiles already resolved: revoking upstream still
        // denies every later read and tile grant path.
        let (mut k, a, _h17, h18, h19, pool) = chain_setup();
        let mut b = call_p18(&mut k, &a, h18, &pool);
        let delegated = k.delegate_received(&mut b, None).unwrap();
        let (turn, _) = k.call(&b, h19, (json!({"n": 2}), delegated), 2, |_, _| true, || panic!()).unwrap();
        k.enqueue_program(Invocation { turn, event: 2 }).unwrap();
        let mut c = k.next_program(19, 2, |_| panic!()).unwrap().turn;
        let plan = k.roi_plan(&[h19]).unwrap();
        let first = k.received_tiles(&mut c, &plan).unwrap().len();
        assert!(first > 0, "the active receipt resolved its tiles");
        assert!(k.revoke(None, a.source(), right, |_, _, _| true));
        assert!(c.cancelled(), "the active P19 turn is fenced");
        assert!(k.received_tiles(&mut c, &plan).is_err());
        assert!(k.received_roi(&mut c).is_err());
        assert!(k.received_rows(&c).is_none());
        assert!(k.received_frame(&c).is_none());
        k.finish(c, Decision::Renew);
        k.finish(b, Decision::Renew);
        k.finish(a, Decision::Renew);
    }
}
#[test]
fn pool_pins_respect_both_capture_contracts_before_dispatch() {
    use hyperreactor_kernel::{
        Ring,
        contract::{TriggerConfig, config::{
            ExternalSpec, FeedSpec, FeedWindow, LatestWindow, ProgramRef,
            Roi as Bounds, SignalSpec, SourceKind, TargetKind,
        }},
    };
    let mut kernel = Kernel::new(2);
    let mut pool = FramePool::new(Roi::new(0, 0, 8, 4).unwrap(), 2).unwrap();
    pool.try_publish(1, |bytes| { bytes.fill(71); Ok(()) }).unwrap();
    let mut handles = Vec::new();
    for (slot, id) in [17, 18].into_iter().enumerate() {
        let rights = Rights::ALL;
        let limits = Limits {
            rights, concurrency: 2.try_into().unwrap(),
            pending_per_trigger: 2.try_into().unwrap(), default: Policy::Ordered,
        };
        assert!(kernel.install_program(id, limits));
        kernel.export(id, "read", Entry {
            rights, access: Access::Concurrent(limits.concurrency), default: Policy::Ordered,
        }).unwrap();
        let mut c = TriggerConfig::default();
        if slot == 0 {
            c.source.kind = SourceKind::External;
            c.source.external = Some(ExternalSpec { channel: "frame".into() });
        } else {
            c.source.kind = SourceKind::Signal;
            c.source.signal = Some(SignalSpec { name: "*".into() });
        }
        c.target.kind = TargetKind::Program;
        c.target.program = Some(ProgramRef { id, version: None, function: "read".into() });
        c.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
        c.limits.expires_at_us = Some(1_000_000);
        c.capture.feeds.push(FeedSpec {
            id: 1,
            roi: Some(Bounds { x: 0, y: 0, w: if slot == 0 { 4 } else { 2 }, h: 4 }),
            window: FeedWindow {
                latest: Some(LatestWindow { count: 1, max_age_ms: 100 }),
                ..Default::default()
            },
            ..Default::default()
        });
        handles.push(kernel.register_config(slot, Ring::Reactor, rights, c.into(), 0).unwrap());
    }
    let (from, to) = (handles[0], handles[1]);
    assert!(kernel.set_call_grant(from, kernel.target(to).unwrap(), true));
    let turn = kernel.deliver_external_to(from, "frame", None, 1, |_| true).unwrap().pop().unwrap();
    kernel.enqueue_program(Invocation { turn, event: 1 }).unwrap();
    let a = kernel.next_program(17, 1, |_| panic!()).unwrap().turn;
    let view = kernel.view_latest(&a, &pool).unwrap();
    assert_eq!(view.bounds(), Roi::new(0, 0, 4, 4).unwrap());
    assert_eq!(view.bytes().len(), 64);
    assert!(kernel.frame_ref_roi(&a, &pool, Roi::new(4, 0, 1, 1).unwrap()).is_none());
    let wide = kernel.frame_ref(&a, &pool).unwrap();
    assert!(kernel.call(&a, to, (json!(0), wide), 2, |_, _| panic!(), || panic!()).is_none());
    let area = Roi::new(1, 1, 1, 1).unwrap();
    let pin = kernel.frame_ref_roi(&a, &pool, area).unwrap();
    let (turn, _) = kernel.call(&a, to, (json!(1), pin), 3, |_, _| true, || panic!()).unwrap();
    kernel.enqueue_program(Invocation { turn, event: 2 }).unwrap();
    let mut b = kernel.next_program(18, 3, |_| panic!()).unwrap().turn;
    assert!(kernel.received_frame(&b).is_none());
    assert_eq!(kernel.received_roi(&mut b).unwrap().bytes(), &[71; 4]);
    kernel.finish(b, Decision::Renew);
    kernel.finish(a, Decision::Renew);
}
