use hyperreactor_kernel::{
    Decision::*, Kernel, Outcome::*, Rights, programs::*, signals::Poll, tools::*, triggers::*,
};
use serde_json::json;

fn spec(source: Source) -> Trigger {
    Trigger {
        source,
        target: Target::Program(7),
        policy: None,
        expires_us: 100,
        max_fires: 10.try_into().unwrap(),
    }
}
fn no_model() -> bool {
    panic!("no LLM")
}
#[test]
fn replies_match_the_originating_turn_even_out_of_order() {
    let mut k = Kernel::new(2);
    let h = k.register(0, Rights::ALL).unwrap();
    let a = k.dispatch(h).unwrap();
    let b = k.dispatch(h).unwrap();
    let to = k
        .register_trigger(1, Rights::ALL, spec(Source::Signal))
        .unwrap();
    let (mut x, rx) = k
        .call(&a, to, json!({"x":1}), 0, |_, _| true, no_model)
        .unwrap();
    let (mut y, ry) = k
        .call(&b, to, json!({"x":2}), 1, |_, _| true, no_model)
        .unwrap();
    assert_eq!(x.arguments(), Some(&json!({"x":1})));
    assert_eq!(x.sender(), Some(h));
    assert_eq!(rx.poll(&k, &a), Poll::Pending);
    assert!(k.reply(&mut y, json!(22)));
    assert!(!k.reply(&mut y, json!(33)));
    assert_eq!(ry.poll(&k, &a), Poll::Cancelled);
    assert_eq!(ry.poll(&k, &b), Poll::Returned(json!(22)));
    assert!(k.reply(&mut x, json!(11)));
    k.finish(x, Renew);
    assert_eq!(rx.poll(&k, &a), Poll::Returned(json!(11)));
    k.finish(y, Renew);
}
#[test]
fn denied_or_cancelled_call_cannot_send_late_results() {
    let mut k = Kernel::new(2);
    let h = k.register(0, Rights::ALL).unwrap();
    let a = k.dispatch(h).unwrap();
    let to = k
        .register_trigger(1, Rights::ALL, spec(Source::Signal))
        .unwrap();
    assert!(
        k.call(&a, to, json!(0), 0, |_, _| false, no_model)
            .is_none()
    );
    let (mut x, rx) = k.call(&a, to, json!(1), 0, |_, _| true, no_model).unwrap();
    let token = x.cancellation().unwrap();
    assert!(k.revoke(None, to, Rights::RUN, |_, _, _| true));
    assert!(token.cancelled());
    assert_eq!(rx.poll(&k, &a), Poll::Cancelled);
    assert!(!k.reply(&mut x, json!(11)));
    assert!(k.signal(&x, to, 1, |_, _| true, no_model).is_none());
    assert_eq!(k.finish(x, Silent), Stopped);
    assert!(k.target(to).is_none());
}
#[test]
fn once_lives_through_effects_and_fire_revocation_until_run_cancel() {
    let mut k = Kernel::new(1);
    let h = k
        .register_trigger(0, Rights::ALL, spec(Source::Once { at_us: 0 }))
        .unwrap();
    let t = k.trigger(h, Event::Timer, 0, no_model).unwrap();
    assert!(k.trigger(h, Event::Timer, 1, no_model).is_none());
    let s = k.program_effect(&t, Action::Capture, 1).unwrap();
    let j = k.next_job(1).unwrap().unwrap();
    k.job_done(j.ticket, true, 2).unwrap();
    assert_eq!(k.collect_local(s), Ok(Status::Success));
    k.revoke(None, h, Rights::HID, |_, _, _| true);
    assert!(
        k.program_effect(&t, Action::Click { x: 1, y: 2 }, 3)
            .is_err()
    );
    k.revoke(None, h, Rights::FIRE, |_, _, _| true);
    assert!(!t.cancelled());
    let a = k.program_effect(&t, Action::Capture, 4).unwrap();
    let b = k.program_effect(&t, Action::Capture, 4).unwrap();
    let j = k.next_job(4).unwrap().unwrap();
    assert!(k.valid_job(j.ticket));
    k.revoke(None, h, Rights::RUN, |_, _, _| true);
    assert!(!k.valid_job(j.ticket));
    assert!(k.next_job(5).unwrap().is_none());
    assert_eq!(k.collect_local(b), Ok(Status::Denied));
    assert!(k.program_effect(&t, Action::Capture, 6).is_err());
    assert_eq!(k.finish(t, Renew), Stopped);
    k.job_done(j.ticket, true, 6).unwrap();
    // `a` was dispatched before RUN was revoked. The device applied it, so
    // its receipt is Success; the never-dispatched `b` above is Denied.
    assert_eq!(k.collect_local(a), Ok(Status::Success));
    assert!(k.target(h).is_none());
}
#[test]
fn revoke_only_one_trigger_in_shared_program_and_expire_other() {
    let mut k = Kernel::new(2);
    k.install_program(
        7,
        Limits {
            default: Policy::Ordered,
            rights: Rights::ALL,
            concurrency: 2.try_into().unwrap(),
            pending_per_trigger: 2.try_into().unwrap(),
        },
    );
    for i in 0..2 {
        let h = k
            .register_trigger(i, Rights::ALL, spec(Source::Once { at_us: 1 }))
            .unwrap();
        let t = k.trigger(h, Event::Timer, 1, no_model).unwrap();
        k.enqueue_program(Invocation {
            turn: t,
            event: i as u64,
        })
        .unwrap();
    }
    let a = k.next_program(7, 2, |_| panic!()).unwrap();
    let b = k.next_program(7, 2, |_| panic!()).unwrap();
    k.revoke(None, a.turn.source(), Rights::RUN, |_, _, _| true);
    assert!(a.turn.cancelled());
    assert!(!b.turn.cancelled());
    k.expire(100);
    assert!(b.turn.cancelled());
    k.fail(a.turn);
    k.fail(b.turn);
}
