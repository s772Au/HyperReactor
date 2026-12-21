use hyperreactor_kernel::{
    Decision::Renew, Handle, Kernel, Rights, Turn, entries::*, programs::*, signals::Poll,
    tools::*, triggers::*,
};
use serde_json::json;
fn cfg(target: Target, source: Source) -> Trigger {
    Trigger {
        target,
        source,
        policy: None,
        expires_us: 100,
        max_fires: 20.try_into().unwrap(),
    }
}
fn rights() -> Rights {
    Rights::FIRE | Rights::RUN | Rights::RENEW
}
fn install(k: &mut Kernel) -> (Target, Target) {
    assert!(k.install_program(
        17,
        Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: Policy::Ordered,
            rights: Rights::ALL
        }
    ));
    let read = k
        .export(
            17,
            "predict",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: Policy::Parallel,
                rights: rights() | Rights::VIEW,
            },
        )
        .unwrap();
    let reset = k
        .export(
            17,
            "reset",
            Entry {
                access: Access::Exclusive,
                default: Policy::Ordered,
                rights: rights(),
            },
        )
        .unwrap();
    (read, reset)
}
fn queue(k: &mut Kernel, t: Turn, event: u64) {
    k.enqueue_program(Invocation { turn: t, event }).unwrap();
}
fn submit(k: &mut Kernel, h: Handle, event: u64) {
    let t = k.trigger(h, Event::External, event, || panic!()).unwrap();
    queue(k, t, event);
}
fn take(k: &mut Kernel, id: u64) -> Option<Invocation> {
    k.next_program(id, 10, |_| panic!())
}

#[test]
fn entry_rights_are_separate_from_call_grants() {
    let mut k = Kernel::new(5);
    let (read, reset) = install(&mut k);
    assert_eq!(k.resolve(17, "predict"), Some(read));
    assert_eq!(k.entry_name(reset), Some("reset"));
    assert!(k.resolve(17, "missing").is_none());
    assert!(
        k.register_trigger(1, rights(), cfg(Target::Program(17), Source::Signal))
            .is_none()
    );
    assert!(
        k.register_trigger(1, rights() | Rights::HID, cfg(read, Source::Signal))
            .is_none()
    );
    let p = k
        .register_trigger(1, rights(), cfg(read, Source::Signal))
        .unwrap();
    let r = k
        .register_trigger(2, rights(), cfg(reset, Source::Signal))
        .unwrap();
    let h = k.register(0, Rights::ALL).unwrap();
    let caller = k.dispatch(h).unwrap();
    assert!(
        k.call(&caller, p, json!(1), 0, |_, _| true, || panic!())
            .is_none()
    );
    assert!(k.set_call_grant(h, read, true));
    assert!(
        k.call(&caller, r, json!(1), 0, |_, _| true, || panic!())
            .is_none()
    );
    let (t, rx) = k
        .call(&caller, p, json!(7), 1, |_, _| true, || panic!())
        .unwrap();
    queue(&mut k, t, 1);
    let mut j = take(&mut k, 17).unwrap();
    assert!(k.program_effect(&j.turn, Action::Capture, 2).is_err());
    assert!(k.reply(&mut j.turn, json!(14)));
    k.finish(j.turn, Renew);
    assert_eq!(rx.poll(&k, &caller), Poll::Returned(json!(14)));
}

#[test]
fn reset_waits_for_readers_and_new_readers_wait_for_reset() {
    let mut k = Kernel::new(5);
    let (read, reset) = install(&mut k);
    let a = k
        .register_trigger(0, rights(), cfg(read, Source::External))
        .unwrap();
    let b = k
        .register_trigger(1, rights(), cfg(read, Source::External))
        .unwrap();
    let r = k
        .register_trigger(
            2,
            rights(),
            Trigger {
                policy: Some(Policy::Parallel),
                ..cfg(reset, Source::External)
            },
        )
        .unwrap();
    submit(&mut k, a, 1);
    submit(&mut k, a, 2);
    submit(&mut k, b, 3);
    let x = take(&mut k, 17).unwrap();
    let y = take(&mut k, 17).unwrap();
    assert!(take(&mut k, 17).is_none());
    k.finish(x.turn, Renew);
    let z = take(&mut k, 17).unwrap();
    assert_eq!(z.event, 3);
    submit(&mut k, r, 4);
    submit(&mut k, a, 5);
    k.finish(y.turn, Renew);
    assert!(take(&mut k, 17).is_none());
    k.fail(z.turn);
    let writer = take(&mut k, 17).unwrap();
    assert_eq!(writer.event, 4);
    assert!(take(&mut k, 17).is_none());
    let cap = k
        .register_trigger(
            3,
            rights() | Rights::VIEW,
            cfg(Target::Kernel(Builtin::Capture), Source::External),
        )
        .unwrap();
    submit(&mut k, cap, 6);
    let shot = take(&mut k, KERNEL_ID).unwrap();
    assert_eq!(shot.event, 6);
    k.finish(shot.turn, Renew);
    k.finish(writer.turn, Renew);
    assert_eq!(take(&mut k, 17).unwrap().event, 5);
}

#[test]
fn grant_revocation_cancels_old_calls_even_after_regrant() {
    let mut k = Kernel::new(3);
    let (read, _) = install(&mut k);
    let p = k
        .register_trigger(1, rights() | Rights::VIEW, cfg(read, Source::Signal))
        .unwrap();
    let h = k.register(0, Rights::ALL).unwrap();
    let caller = k.dispatch(h).unwrap();
    k.set_call_grant(h, read, true);
    let (x, rx) = k
        .call(&caller, p, json!(1), 1, |_, _| true, || panic!())
        .unwrap();
    let (y, ry) = k
        .call(&caller, p, json!(2), 2, |_, _| true, || panic!())
        .unwrap();
    queue(&mut k, x, 1);
    queue(&mut k, y, 2);
    let mut active = take(&mut k, 17).unwrap();
    let s = k.program_effect(&active.turn, Action::Capture, 10).unwrap();
    let job = k.next_job(10).unwrap().unwrap();
    k.set_call_grant(h, read, false);
    k.set_call_grant(h, read, true);
    assert!(!k.valid_job(job.ticket));
    assert!(!k.reply(&mut active.turn, json!(0)));
    assert_eq!(rx.poll(&k, &caller), Poll::Cancelled);
    assert_eq!(ry.poll(&k, &caller), Poll::Cancelled);
    let mut recycled = vec![];
    assert!(k.next_program(17, 10, |e| recycled.push(e)).is_none());
    assert_eq!(recycled, [2]);
    k.job_done(job.ticket, false, 11).unwrap();
    assert_eq!(k.collect_local(s), Ok(Status::Denied));
    k.fail(active.turn);
}

#[test]
fn kernel_click_is_typed_and_shares_resources_with_streamed_calls() {
    let mut k = Kernel::new(4);
    for b in Builtin::ALL {
        assert_eq!(k.resolve(KERNEL_ID, b.name()), Some(Target::Kernel(*b)));
    }
    let click = k.resolve(KERNEL_ID, "click").unwrap();
    let p = k
        .register_trigger(1, rights() | Rights::HID, cfg(click, Source::Signal))
        .unwrap();
    let h = k.register(0, Rights::ALL).unwrap();
    k.set_call_grant(h, click, true);
    let caller = k.dispatch(h).unwrap();
    let (t, rx) = k
        .call(
            &caller,
            p,
            json!({"x":12,"y":7}),
            1,
            |_, _| true,
            || panic!(),
        )
        .unwrap();
    queue(&mut k, t, 1);
    let run = take(&mut k, KERNEL_ID).unwrap();
    let t = k
        .program_action(
            run.turn,
            Action::Type {
                text: "wrong".into(),
            },
            10,
        )
        .unwrap_err();
    let s = k.invoke_kernel(t, 10).unwrap();
    let job = k.next_job(10).unwrap().unwrap();
    assert!(matches!(job.action, Action::Click { x: 12, y: 7 }));
    let t = k.dispatch(h).unwrap();
    let other = k.open_stream(t, 10).unwrap();
    k.tool_chunk(other, 1, br#"{"action":{"click":{"x":1,"y":2}}}"#, true, 10)
        .unwrap();
    assert!(k.next_job(10).unwrap().is_none());
    k.job_done(job.ticket, true, 11).unwrap();
    k.collect_result(s, Renew, json!("ok")).unwrap();
    assert_eq!(rx.poll(&k, &caller), Poll::Returned(json!("ok")));
    assert!(k.next_job(11).unwrap().is_some());
}

#[test]
fn exclusive_self_call_cannot_wait_on_its_own_reader() {
    let mut k = Kernel::new(2);
    let (_, reset) = install(&mut k);
    let read = k
        .export(
            17,
            "observe",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: Policy::Ordered,
                rights: rights() | Rights::SIGNAL,
            },
        )
        .unwrap();
    let h = k
        .register_trigger(0, rights() | Rights::SIGNAL, cfg(read, Source::External))
        .unwrap();
    let r = k
        .register_trigger(1, rights(), cfg(reset, Source::Signal))
        .unwrap();
    assert!(k.set_call_grant(h, reset, true));
    submit(&mut k, h, 1);
    let running = take(&mut k, 17).unwrap();
    assert!(
        k.call(&running.turn, r, json!({}), 2, |_, _| true, || panic!())
            .is_none()
    );
    let t = k
        .signal(&running.turn, r, 3, |_, _| true, || panic!())
        .unwrap();
    queue(&mut k, t, 2);
    assert!(take(&mut k, 17).is_none());
    k.finish(running.turn, Renew);
    assert_eq!(take(&mut k, 17).unwrap().event, 2);
}
#[test]
fn individual_kernel_denial_fences_old_click_but_preserves_typing() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.tool_chunk(s, 1, br#"{"action":{"click":{"x":1,"y":2}}}"#, true, 1)
        .unwrap();
    k.tool_chunk(s, 2, br#"{"action":{"type":{"text":"ok"}}}"#, true, 1)
        .unwrap();
    let click = Target::Kernel(Builtin::Click);
    k.set_call_grant(h, click, false);
    k.set_call_grant(h, click, true);
    let j = k.next_job(2).unwrap().unwrap();
    assert!(matches!(j.action, Action::Type { .. }));
    assert_eq!(k.status(s, 1), Some(Status::Denied));
}
