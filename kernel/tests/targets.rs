use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    roi::Roi,
    targets::{Candidate, TargetSet},
    tools::{Action, Status, Stream, Submission},
    tracking::Identity,
    triggers::*,
};
use std::sync::Arc;
fn fixture() -> (Kernel, [Handle; 2]) {
    let mut k = Kernel::new(2);
    let hs = [0, 1].map(|i| {
        k.register_trigger(
            i,
            Rights::ALL,
            Trigger {
                target: Target::Program(90 + i as u64),
                source: Source::External,
                expires_us: 10000,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap()
    });
    (k, hs)
}
fn set() -> TargetSet {
    TargetSet::new(Roi::new(0, 0, 100, 100).unwrap(), 50)
}
fn item(object: u64, generation: u64, x: i32) -> Candidate {
    Candidate {
        id: Identity {
            namespace: 1,
            object,
            generation,
        },
        bounds: Roi::new(x, 1, 1, 1).unwrap(),
    }
}
fn queue(k: &mut Kernel, h: Handle, set: &TargetSet, now: u64) -> Stream {
    let t = k.trigger(h, Event::External, now, || panic!()).unwrap();
    k.program_any_click(t, &set.grant(h), now, |_, _| true)
        .unwrap()
}
fn apply(k: &mut Kernel, s: Stream, now: u64, x: Option<i32>, reply: Submission) -> Status {
    let mut called = false;
    k.dispatch_next(
        || now,
        |_, j, _| {
            called = true;
            assert!(matches!(j.action,Action::Click{x:a,y:1} if Some(a)==x));
            reply
        },
    )
    .unwrap();
    assert_eq!(called, x.is_some());
    k.collect_program(s, Decision::Renew).unwrap().0
}
#[test]
fn late_binding_and_consumption_survive_movement_and_disappearance() {
    let (mut k, [a, b]) = fixture();
    let set = set();
    let first = queue(&mut k, a, &set, 0);
    let second = queue(&mut k, b, &set, 0);
    assert!(k.next_job(0).unwrap().is_none());
    assert!(set.publish(1, 1, vec![item(1, 1, 4), item(2, 1, 7)]));
    assert_eq!(
        apply(&mut k, first, 1, Some(4), Submission::Complete),
        Status::Success
    );
    assert!(set.publish(2, 2, vec![]));
    assert!(set.publish(3, 3, vec![item(1, 1, 9), item(2, 1, 8)]));
    assert_eq!(
        apply(&mut k, second, 3, Some(8), Submission::Complete),
        Status::Success
    );
    let s = queue(&mut k, a, &set, 4);
    assert_eq!(
        apply(&mut k, s, 4, None, Submission::Complete),
        Status::ConditionFailed
    );
    assert!(set.publish(4, 5, vec![item(1, 2, 5)]));
    let s = queue(&mut k, a, &set, 5);
    assert_eq!(
        apply(&mut k, s, 5, Some(5), Submission::Complete),
        Status::Success
    );
}
#[test]
fn in_flight_reservation_is_shared_and_release_follows_real_effect() {
    let (mut k, [a, _]) = fixture();
    let (mut k2, [b, _]) = fixture();
    let set = set();
    assert!(set.publish(1, 0, vec![item(1, 1, 4)]));
    let s = queue(&mut k, a, &set, 0);
    let (ticket, status) = k
        .dispatch_next(|| 0, |_, _, _| Submission::InFlight)
        .unwrap()
        .unwrap();
    assert_eq!(status, Status::Running);
    let other = queue(&mut k2, b, &set, 1);
    assert_eq!(
        apply(&mut k2, other, 1, None, Submission::Complete),
        Status::ConditionFailed
    );
    k.job_done(ticket, false, 2).unwrap();
    assert_eq!(
        k.collect_program(s, Decision::Renew).unwrap().0,
        Status::Failed
    );
    let s = queue(&mut k2, b, &set, 3);
    let (ticket, _) = k2
        .dispatch_next(|| 3, |_, _, _| Submission::InFlight)
        .unwrap()
        .unwrap();
    assert!(k2.revoke(None, b, Rights::VIEW, |_, _, _| true));
    k2.job_done(ticket, true, 4).unwrap();
    // The click was already dispatched and the device applied it. Revoking
    // VIEW after dispatch fences new work, but the applied receipt stays
    // truthful Success for this Program round.
    assert_eq!(
        k2.collect_program(s, Decision::Renew).unwrap().0,
        Status::Success
    );
    let s = queue(&mut k, a, &set, 5);
    assert_eq!(
        apply(&mut k, s, 5, None, Submission::Complete),
        Status::ConditionFailed
    );
}
#[test]
fn refresh_during_validation_rejects_and_failed_actions_release() {
    let (mut k, [a, b]) = fixture();
    let set = Arc::new(set());
    assert!(set.publish(1, 0, vec![item(1, 1, 4)]));
    let t = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let change = set.clone();
    let s = k
        .program_any_click(t, &set.grant(a), 0, move |_, _| {
            change.publish(2, 1, vec![item(1, 1, 5)])
        })
        .unwrap();
    assert_eq!(
        apply(&mut k, s, 1, None, Submission::Complete),
        Status::ConditionFailed
    );
    let s = queue(&mut k, b, &set, 2);
    assert_eq!(
        apply(&mut k, s, 2, Some(5), Submission::Failed),
        Status::Failed
    );
    let s = queue(&mut k, a, &set, 3);
    assert_eq!(
        apply(&mut k, s, 3, Some(5), Submission::Complete),
        Status::Success
    );
}
#[test]
fn grants_expiry_and_invalid_snapshots_fail_closed() {
    let (mut k, [a, b]) = fixture();
    let set = set();
    let t = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let t = k
        .program_any_click(t, &set.grant(b), 0, |_, _| true)
        .unwrap_err();
    k.finish(t, Decision::Renew);
    assert!(set.publish(1, 0, vec![item(1, 1, 4)]));
    let s = queue(&mut k, b, &set, 60);
    assert_eq!(
        apply(&mut k, s, 60, None, Submission::Complete),
        Status::ConditionFailed
    );
    assert!(set.publish(2, 61, vec![item(1, 1, 4)]));
    assert!(!set.publish(3, 62, vec![item(1, 1, 4), item(1, 1, 5)]));
    assert!(!set.publish(2, 62, vec![item(1, 1, 4)]));
    let s = queue(&mut k, b, &set, 63);
    assert_eq!(
        apply(&mut k, s, 63, None, Submission::Complete),
        Status::ConditionFailed
    );
}
