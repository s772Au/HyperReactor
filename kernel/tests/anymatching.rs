//! Dynamic AnyMatching: members are re-evaluated when the pointer is reserved,
//! reservations are shared by logical task key, a member is consumed only after
//! the host confirms success, and every ledger stays bounded.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    roi::Roi,
    targets::{
        Candidate, Disposition, LedgerLimits, LedgerStats, Member, Observation, QuarantineReason,
        QuarantinedMember, Receipt, ReservationState, Resolution, Scene, Swept, TargetSet, TaskKey,
    },
    tools::{Action, Status, Stream, Submission, Ticket},
    tracking::Identity,
    triggers::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

const TASK: TaskKey = TaskKey { scope: 1, id: 1 };
const OTHER: TaskKey = TaskKey { scope: 1, id: 2 };
const ELSEWHERE: TaskKey = TaskKey { scope: 2, id: 1 };

fn fixture() -> (Kernel, [Handle; 2]) {
    let mut k = Kernel::new(2);
    let hs = [0, 1].map(|i| {
        k.register_trigger(
            i,
            Rights::ALL,
            Trigger {
                target: Target::Program(90 + i as u64),
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 1000.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap()
    });
    (k, hs)
}

/// Synthetic page: whatever it shows is the latest observation.
#[derive(Clone, Default)]
struct Page(Arc<Mutex<Option<Observation>>>);
impl Page {
    fn show(&self, version: u64, at: u64, members: Vec<Member>) {
        self.show_in(1, 1, version, at, members);
    }
    fn show_in(&self, namespace: u64, epoch: u64, version: u64, at: u64, members: Vec<Member>) {
        *self.0.lock().unwrap() = Some(Observation {
            scene: Scene { namespace, epoch },
            version,
            captured_us: at,
            members,
        });
    }
    fn hide(&self) {
        *self.0.lock().unwrap() = None;
    }
    fn source(&self) -> impl Fn(u64) -> Option<Observation> + Send + Sync + 'static {
        let cell = self.0.clone();
        move |_| cell.lock().unwrap().clone()
    }
}

fn id(object: u64) -> Identity {
    Identity {
        namespace: 1,
        object,
        generation: 1,
    }
}
fn member(object: u64, x: i32) -> Member {
    Member {
        id: id(object),
        bounds: Roi::new(x, 1, 1, 1).unwrap(),
        visible: true,
    }
}
/// `n` members laid out inside the authorized region, object numbers from 1.
fn crowd(n: u64) -> Vec<Member> {
    (0..n)
        .map(|i| Member {
            id: id(i + 1),
            bounds: Roi::new((i % 100) as i32, 1 + (i / 100) as i32, 1, 1).unwrap(),
            visible: true,
        })
        .collect()
}
fn hidden(object: u64, x: i32) -> Member {
    Member {
        visible: false,
        ..member(object, x)
    }
}
/// A reservation lives 100 µs, a task key 10 ms, observations age out after 1 ms.
fn limits() -> LedgerLimits {
    LedgerLimits::new(100, 10_000)
}
fn dynamic_set(page: &Page, limits: LedgerLimits) -> TargetSet {
    TargetSet::with_source(
        Roi::new(0, 0, 100, 100).unwrap(),
        1_000,
        page.source(),
        limits,
    )
    .unwrap()
}
fn queue(k: &mut Kernel, h: Handle, set: &TargetSet, task: TaskKey, now: u64) -> Stream {
    let t = k.trigger(h, Event::External, now, || panic!()).unwrap();
    k.program_any_click_dynamic(t, &set.grant(h), task, now, |_, _| true)
        .unwrap()
}
/// Run one queued round. `at` is the position the device would receive.
fn dispatch(k: &mut Kernel, now: u64, reply: Submission) -> (Option<(i32, i32)>, Ticket, Status) {
    let mut at = None;
    let (ticket, status) = k
        .dispatch_next(
            || now,
            |_, job, _| {
                if let Action::Click { x, y } = &job.action {
                    at = Some((*x, *y));
                }
                reply
            },
        )
        .unwrap()
        .expect("a queued round");
    (at, ticket, status)
}
fn collect(k: &mut Kernel, s: Stream) -> Status {
    k.collect_program(s, Decision::Renew).unwrap().0
}

#[test]
fn members_are_reevaluated_when_the_pointer_is_reserved() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);
    assert!(set.refresh(0));
    assert_eq!(set.snapshot().unwrap().members, vec![member(1, 4)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    // The queued round meets a different set than the last snapshot: member 1 is
    // gone and member 2 appeared.
    page.show(2, 1, vec![member(2, 7)]);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((7, 1)), Status::Success));
    assert_eq!(set.snapshot().unwrap().members, vec![member(2, 7)]);
    assert_eq!(
        set.receipt(first, Receipt::Success, 1),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, first), Status::Success);

    // A member that disappeared is not served from the old snapshot.
    page.show(3, 2, vec![member(3, 9), member(4, 11)]);
    assert!(set.refresh(2));
    let second = queue(&mut k, a, &set, TASK, 2);
    page.show(4, 3, vec![member(4, 12)]);
    let (at, _, status) = dispatch(&mut k, 3, Submission::Complete);
    assert_eq!((at, status), (Some((12, 1)), Status::Success));
    assert_eq!(
        set.receipt(second, Receipt::Success, 3),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, second), Status::Success);

    // Only visible members are actionable.
    page.show(5, 4, vec![hidden(5, 20), member(6, 21)]);
    let third = queue(&mut k, a, &set, TASK, 4);
    let (at, _, status) = dispatch(&mut k, 4, Submission::Complete);
    assert_eq!((at, status), (Some((21, 1)), Status::Success));
    assert_eq!(
        set.receipt(third, Receipt::Failure, 4),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, third), Status::Success);
    page.show(6, 5, vec![hidden(5, 20), hidden(6, 21)]);
    let fourth = queue(&mut k, a, &set, TASK, 5);
    let (at, _, status) = dispatch(&mut k, 5, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, fourth), Status::ConditionFailed);

    // No observation serves nothing and keeps the last snapshot.
    page.hide();
    let fifth = queue(&mut k, a, &set, TASK, 6);
    let (at, _, status) = dispatch(&mut k, 6, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, fifth), Status::ConditionFailed);
    assert_eq!(set.snapshot().unwrap().version, 6);
}

#[test]
fn one_task_key_shares_dedup_across_triggers_rounds_and_kernels() {
    let (mut k, [a, b]) = fixture();
    let (mut k2, [c, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    let second = queue(&mut k, b, &set, TASK, 0);
    let third = queue(&mut k2, c, &set, TASK, 0);

    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    assert_eq!(set.ledger_stats(TASK).held, 1);
    // Another kernel, same key: the in-flight member is not offered twice.
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k2, third), Status::ConditionFailed);
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(collect(&mut k, first), Status::Success);

    // A device report is not consumption: the member stays held for this key.
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, second), Status::ConditionFailed);

    // Another id in the same scope, and the same id in another scope, are independent.
    let other = queue(&mut k, b, &set, OTHER, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(other, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, other), Status::Success);
    let elsewhere = queue(&mut k2, c, &set, ELSEWHERE, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(elsewhere, Receipt::Failure, 0),
        Disposition::Released
    );
    assert_eq!(collect(&mut k2, elsewhere), Status::Success);

    // The first key confirms, and its next round takes the other member.
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    page.show(2, 1, vec![member(1, 4), member(2, 8)]);
    let fourth = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((8, 1)), Status::Success));
    assert_eq!(
        set.receipt(fourth, Receipt::Success, 1),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fourth), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 2);
    assert_eq!(set.ledger_stats(OTHER).consumed, 1);
    assert_eq!(set.ledger_stats(ELSEWHERE).consumed, 0);
}

#[test]
fn a_member_is_consumed_only_by_a_confirmed_success() {
    let (mut k, [a, b]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);

    // Device success alone consumes nothing.
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    let stats = set.ledger_stats(TASK);
    assert_eq!((stats.consumed, stats.held), (0, 1));
    let info = set.reservation(first).unwrap();
    assert_eq!(
        (info.state, info.device_reported),
        (ReservationState::Reported, Some(true))
    );
    let second = queue(&mut k, b, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, second), Status::ConditionFailed);

    // A confirmed success consumes the member for good.
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(set.reservation(first), None);
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Unknown
    );
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
    let third = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, third), Status::ConditionFailed);
    assert_eq!(collect(&mut k, first), Status::Success);

    // A failed effect releases the member once the host says so.
    page.show(2, 1, vec![member(1, 4), member(2, 9)]);
    let fourth = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Failed);
    assert_eq!((at, status), (Some((9, 1)), Status::Failed));
    assert_eq!(set.ledger_stats(TASK).held, 1);
    assert_eq!(
        set.receipt(fourth, Receipt::Failure, 1),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, fourth), Status::Failed);
    let fifth = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((9, 1)), Status::Success));
    assert_eq!(
        set.receipt(fifth, Receipt::Success, 1),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fifth), Status::Success);

    // An uncertain outcome quarantines the member.
    page.show(3, 2, vec![member(3, 14)]);
    let sixth = queue(&mut k, a, &set, TASK, 2);
    let (at, ticket, status) = dispatch(&mut k, 2, Submission::InFlight);
    assert_eq!((at, status), (Some((14, 1)), Status::Running));
    k.job_done(ticket, false, 2).unwrap();
    assert_eq!(collect(&mut k, sixth), Status::Failed);
    assert_eq!(
        set.receipt(sixth, Receipt::Uncertain, 2),
        Disposition::Quarantined
    );
    assert_eq!(set.ledger_stats(TASK).quarantined, 1);
    // It is not retried.
    let seventh = queue(&mut k, b, &set, TASK, 2);
    let (at, _, status) = dispatch(&mut k, 2, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, seventh), Status::ConditionFailed);
    // It is not released by time, and the idle TTL does not touch it either.
    let swept = set.sweep(1_000_000);
    assert_eq!((swept.released, swept.quarantined), (0, 0));
    assert_eq!(set.ledger_stats(TASK).quarantined, 1);
    page.show(4, 1_000_000, vec![member(3, 14)]);
    let eighth = queue(&mut k, b, &set, TASK, 1_000_000);
    let (at, _, status) = dispatch(&mut k, 1_000_000, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, eighth), Status::ConditionFailed);
    // The host decides it did not happen.
    assert_eq!(
        set.resolve_quarantine(TASK, id(3), Resolution::Released, 1_000_000),
        Disposition::Released
    );
    assert_eq!(
        set.resolve_quarantine(TASK, id(3), Resolution::Released, 1_000_000),
        Disposition::Unknown
    );
    let ninth = queue(&mut k, b, &set, TASK, 1_000_000);
    let (at, _, status) = dispatch(&mut k, 1_000_000, Submission::Complete);
    assert_eq!((at, status), (Some((14, 1)), Status::Success));
    assert_eq!(
        set.receipt(ninth, Receipt::Success, 1_000_000),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, ninth), Status::Success);

    // An uncertain receipt after a successful device report quarantines as well,
    // and the host can decide it did happen.
    page.show(5, 1_000_001, vec![member(4, 20)]);
    let tenth = queue(&mut k, a, &set, TASK, 1_000_001);
    let (at, _, status) = dispatch(&mut k, 1_000_001, Submission::Complete);
    assert_eq!((at, status), (Some((20, 1)), Status::Success));
    assert_eq!(
        set.receipt(tenth, Receipt::Uncertain, 1_000_001),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, tenth), Status::Success);
    assert_eq!(
        set.resolve_quarantine(TASK, id(4), Resolution::Consumed, 1_000_001),
        Disposition::Consumed
    );
    let eleventh = queue(&mut k, a, &set, TASK, 1_000_001);
    let (at, _, status) = dispatch(&mut k, 1_000_001, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, eleventh), Status::ConditionFailed);
    assert_eq!(set.ledger_stats(TASK).quarantined, 0);
}

#[test]
fn identity_follows_presence_scene_and_generation() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(7, 4)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, first), Status::Success);

    // The page keeps the same DOM object, even moved: the same member.
    page.show(2, 1, vec![member(7, 30)]);
    let second = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, second), Status::ConditionFailed);

    // The object number comes back after a gap without a new generation: a
    // different member, even though the identity triple is the same.
    page.show(3, 2, vec![]);
    assert!(set.refresh(2));
    page.show(4, 3, vec![member(7, 4)]);
    let third = queue(&mut k, a, &set, TASK, 3);
    let (at, _, status) = dispatch(&mut k, 3, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(third, Receipt::Success, 3),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, third), Status::Success);

    // A new generation is a new identity even without a gap.
    let next = Member {
        id: Identity {
            generation: 2,
            ..id(7)
        },
        ..member(7, 4)
    };
    page.show(5, 4, vec![next]);
    let fourth = queue(&mut k, a, &set, TASK, 4);
    let (at, _, status) = dispatch(&mut k, 4, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(fourth, Receipt::Success, 4),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fourth), Status::Success);

    // A scene reset clears the set: nothing is deduplicated across scenes.
    page.show(6, 5, vec![member(9, 50)]);
    let fifth = queue(&mut k, a, &set, TASK, 5);
    let (at, _, status) = dispatch(&mut k, 5, Submission::Complete);
    assert_eq!((at, status), (Some((50, 1)), Status::Success));
    assert_eq!(
        set.receipt(fifth, Receipt::Success, 5),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fifth), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 3);
    page.show_in(1, 2, 7, 6, vec![member(9, 50)]);
    let sixth = queue(&mut k, a, &set, TASK, 6);
    let (at, _, status) = dispatch(&mut k, 6, Submission::Complete);
    assert_eq!((at, status), (Some((50, 1)), Status::Success));
    assert_eq!(
        set.snapshot().unwrap().scene,
        Scene {
            namespace: 1,
            epoch: 2
        }
    );
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
    assert_eq!(
        set.receipt(sixth, Receipt::Success, 6),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, sixth), Status::Success);

    // A different page instance is a different scene, with its own namespace.
    let other = Member {
        id: Identity {
            namespace: 2,
            ..id(9)
        },
        ..member(9, 50)
    };
    page.show_in(2, 1, 8, 7, vec![other]);
    let seventh = queue(&mut k, a, &set, TASK, 7);
    let (at, _, status) = dispatch(&mut k, 7, Submission::Complete);
    assert_eq!((at, status), (Some((50, 1)), Status::Success));
    assert_eq!(
        set.receipt(seventh, Receipt::Success, 7),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, seventh), Status::Success);

    // Members of two instances in one observation are malformed: nothing is
    // served and the last snapshot stays.
    page.show(9, 8, vec![member(9, 50), other]);
    let eighth = queue(&mut k, a, &set, TASK, 8);
    let (at, _, status) = dispatch(&mut k, 8, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, eighth), Status::ConditionFailed);
    assert_eq!(set.snapshot().unwrap().version, 8);
    // A member outside the authorized region, a duplicate identity and a stale
    // or zero version are malformed too.
    let outside = Member {
        bounds: Roi::new(500, 1, 1, 1).unwrap(),
        ..member(9, 50)
    };
    for bad in [
        (10, vec![outside]),
        (11, vec![member(9, 50), member(9, 51)]),
        (8, vec![member(9, 50)]),
        (0, vec![member(9, 50)]),
    ] {
        page.show(bad.0, 8, bad.1.clone());
        let s = queue(&mut k, a, &set, TASK, 8);
        let (at, _, status) = dispatch(&mut k, 8, Submission::Complete);
        assert_eq!((at, status), (None, Status::ConditionFailed), "{bad:?}");
        assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    }
    assert_eq!(set.snapshot().unwrap().version, 8);
}

#[test]
fn ledgers_stay_bounded_and_reservations_time_out() {
    // Quarantined identities are capped; a full quarantine fails closed.
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            quarantine_limit: 2,
            ..limits()
        },
    );
    for (i, object) in [1, 2].into_iter().enumerate() {
        let now = i as u64;
        page.show(i as u64 + 1, now, vec![member(object, 10 + object as i32)]);
        let s = queue(&mut k, a, &set, TASK, now);
        let (at, _, status) = dispatch(&mut k, now, Submission::Complete);
        assert_eq!(
            (at, status),
            (Some((10 + object as i32, 1)), Status::Success)
        );
        assert_eq!(
            set.receipt(s, Receipt::Uncertain, now),
            Disposition::Quarantined
        );
        assert_eq!(collect(&mut k, s), Status::Success);
    }
    page.show(3, 2, vec![member(3, 13)]);
    let s = queue(&mut k, a, &set, TASK, 2);
    let (at, _, status) = dispatch(&mut k, 2, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    assert_eq!(set.ledger_stats(TASK).quarantined, 2);
    assert_eq!(
        set.resolve_quarantine(TASK, id(1), Resolution::Consumed, 2),
        Disposition::Consumed
    );
    let s = queue(&mut k, a, &set, TASK, 2);
    let (at, _, status) = dispatch(&mut k, 2, Submission::Complete);
    assert_eq!((at, status), (Some((13, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Failure, 2), Disposition::Released);
    assert_eq!(collect(&mut k, s), Status::Success);
    assert_eq!(set.ledger_stats(TASK).quarantined, 1);

    // Reservations time out. An effect that cannot have happened is released;
    // one that may have happened is quarantined.
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);
    let failed = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Failed);
    assert_eq!((at, status), (Some((4, 1)), Status::Failed));
    assert_eq!(collect(&mut k, failed), Status::Failed);
    let info = set.reservation(failed).unwrap();
    assert_eq!(
        (info.state, info.device_reported, info.expires_us),
        (ReservationState::Reported, Some(false), 100)
    );
    page.show(2, 1, vec![member(2, 8)]);
    let reported = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((8, 1)), Status::Success));
    assert_eq!(collect(&mut k, reported), Status::Success);
    page.show(3, 1, vec![member(3, 9)]);
    let started = queue(&mut k, a, &set, TASK, 1);
    let (at, ticket, status) = dispatch(&mut k, 1, Submission::InFlight);
    assert_eq!((at, status), (Some((9, 1)), Status::Running));
    assert_eq!(
        set.reservation(started).unwrap().state,
        ReservationState::Started
    );
    assert_eq!(
        set.sweep(101),
        Swept {
            released: 1,
            quarantined: 2,
            stale: 0,
            tasks: 0
        }
    );
    assert_eq!(set.reservation(failed), None);
    assert_eq!(set.reservation(reported), None);
    assert_eq!(set.reservation(started), None);
    let stats = set.ledger_stats(TASK);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 2, 0));
    // A late receipt for a timed-out reservation changes nothing.
    assert_eq!(
        set.receipt(started, Receipt::Failure, 101),
        Disposition::Unknown
    );
    k.job_done(ticket, false, 101).unwrap();
    assert_eq!(collect(&mut k, started), Status::Failed);
    page.show(4, 101, vec![member(2, 8), member(3, 9)]);
    let s = queue(&mut k, a, &set, TASK, 101);
    let (at, _, status) = dispatch(&mut k, 101, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    for object in [2, 3] {
        assert_eq!(
            set.resolve_quarantine(TASK, id(object), Resolution::Released, 101),
            Disposition::Released
        );
    }
    let s = queue(&mut k, a, &set, TASK, 101);
    let (at, _, status) = dispatch(&mut k, 101, Submission::Complete);
    assert_eq!((at, status), (Some((8, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 101), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);

    // An idle task key drops its consumed identities, never a quarantined one.
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 8)]);
    let s = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 0), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);
    page.show(2, 10_001, vec![member(1, 4), member(2, 8)]);
    assert_eq!(set.sweep(10_001).tasks, 1);
    let s = queue(&mut k, a, &set, TASK, 10_001);
    let (at, _, status) = dispatch(&mut k, 10_001, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(s, Receipt::Uncertain, 10_001),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, s), Status::Success);
    assert_eq!(set.sweep(20_002), Swept::default());
    assert_eq!(set.ledger_stats(TASK).quarantined, 1);

    // Task keys are capped. A key with a quarantined member is never evicted.
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            task_limit: 1,
            ..limits()
        },
    );
    page.show(1, 0, vec![member(1, 4)]);
    let s = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(s, Receipt::Uncertain, 0),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, s), Status::Success);
    let s = queue(&mut k, a, &set, OTHER, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    assert!(set.release_task(TASK, 0));
    let s = queue(&mut k, a, &set, OTHER, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 0), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);
    // An idle key without undecided members is evicted to make room.
    let s = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 1), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);
    assert_eq!(set.ledger_stats(OTHER).consumed, 0);
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
}

#[test]
fn task_keys_are_released_by_confirmation_or_by_the_host() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    // A task with an undecided member cannot be confirmed successful.
    assert!(!set.confirm_task(TASK, 0));
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(collect(&mut k, first), Status::Success);
    assert!(!set.confirm_task(TASK, 0));
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
    // Confirmed success releases the key: the next logical task may reuse it.
    assert!(set.confirm_task(TASK, 0));
    assert!(!set.confirm_task(TASK, 0));
    assert_eq!(set.ledger_stats(TASK), LedgerStats::default());
    let second = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(second, Receipt::Uncertain, 0),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, second), Status::Success);
    // A quarantined member blocks confirmation; an explicit release drops it.
    assert!(!set.confirm_task(TASK, 0));
    assert!(set.release_task(TASK, 0));
    assert!(!set.release_task(TASK, 0));
    assert_eq!(set.ledger_stats(TASK), LedgerStats::default());
    let third = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(third, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, third), Status::Success);
    // Releasing a key does not touch another one.
    assert!(set.release_task(TASK, 0));
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
}

#[test]
fn final_validation_and_entry_points() {
    let (mut k, [a, b]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);

    // A refresh during validation rejects the action and frees the reservation.
    let t = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let change = page.clone();
    let moved = k
        .program_any_click_dynamic(t, &set.grant(a), TASK, 0, move |_, _| {
            change.show(2, 0, vec![member(1, 5)]);
            true
        })
        .unwrap();
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, moved), Status::ConditionFailed);
    assert_eq!(set.reservation(moved), None);
    assert_eq!(set.ledger_stats(TASK).held, 0);

    // The member is served where it is now.
    let s = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((5, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Failure, 0), Disposition::Released);
    assert_eq!(collect(&mut k, s), Status::Success);

    // A refusing check releases the reservation too.
    let t = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let refused = k
        .program_any_click_dynamic(t, &set.grant(a), TASK, 0, |_, _| false)
        .unwrap();
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, refused), Status::ConditionFailed);
    assert_eq!(set.reservation(refused), None);
    assert_eq!(set.ledger_stats(TASK).held, 0);

    // A member that vanished during validation is not started.
    page.show(3, 0, vec![member(2, 9)]);
    let t = k.trigger(b, Event::External, 0, || panic!()).unwrap();
    let vanish = page.clone();
    let gone = k
        .program_any_click_dynamic(t, &set.grant(b), TASK, 0, move |_, _| {
            vanish.show(4, 0, vec![]);
            true
        })
        .unwrap();
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, gone), Status::ConditionFailed);
    assert_eq!(set.ledger_stats(TASK).held, 0);

    // The legacy entry points do not serve a dynamic set.
    let t = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let t = k
        .program_any_click(t, &set.grant(a), 0, |_, _| true)
        .unwrap_err();
    k.finish(t, Decision::Renew);
    assert!(!set.publish(
        5,
        0,
        vec![Candidate {
            id: id(1),
            bounds: Roi::new(4, 1, 1, 1).unwrap(),
        }]
    ));
    // A grant for another trigger, and a set without a source.
    let t = k.trigger(b, Event::External, 0, || panic!()).unwrap();
    let t = k
        .program_any_click_dynamic(t, &set.grant(a), TASK, 0, |_, _| true)
        .unwrap_err();
    k.finish(t, Decision::Renew);
    let legacy = TargetSet::new(Roi::new(0, 0, 100, 100).unwrap(), 50);
    let t = k.trigger(b, Event::External, 0, || panic!()).unwrap();
    let t = k
        .program_any_click_dynamic(t, &legacy.grant(b), TASK, 0, |_, _| true)
        .unwrap_err();
    k.finish(t, Decision::Renew);
    assert!(!legacy.refresh(0));
    assert_eq!(legacy.snapshot(), None);
    assert_eq!(legacy.receipt(s, Receipt::Success, 0), Disposition::Unknown);
    assert_eq!(
        legacy.resolve_quarantine(TASK, id(1), Resolution::Released, 0),
        Disposition::Unknown
    );
    assert!(!legacy.release_task(TASK, 0));
    assert!(!legacy.confirm_task(TASK, 0));
    assert_eq!(legacy.sweep(0), Swept::default());
    assert_eq!(legacy.ledger_stats(TASK), LedgerStats::default());
    assert_eq!(legacy.reservation(s), None);
    assert!(legacy.quarantined(TASK).is_empty());
    assert_eq!(legacy.unconfirmed_leases(), 0);
    // Any zero limit is refused.
    for zero in [
        LedgerLimits {
            lease_ttl_us: 0,
            ..limits()
        },
        LedgerLimits {
            task_ttl_us: 0,
            ..limits()
        },
        LedgerLimits {
            consumed_limit: 0,
            ..limits()
        },
        LedgerLimits {
            quarantine_limit: 0,
            ..limits()
        },
        LedgerLimits {
            task_limit: 0,
            ..limits()
        },
    ] {
        assert!(
            TargetSet::with_source(Roi::new(0, 0, 100, 100).unwrap(), 50, page.source(), zero)
                .is_none()
        );
    }
}

#[test]
fn success_needs_a_successful_device_report() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 9)]);

    // Before dispatch there is no reservation at all.
    let failed = queue(&mut k, a, &set, TASK, 0);
    assert_eq!(
        set.receipt(failed, Receipt::Success, 0),
        Disposition::Unknown
    );
    assert_eq!(set.reservation(failed), None);

    // The device reported failure: a host Success cannot consume.
    let (at, _, status) = dispatch(&mut k, 0, Submission::Failed);
    assert_eq!((at, status), (Some((4, 1)), Status::Failed));
    assert_eq!(
        set.reservation(failed).unwrap().device_reported,
        Some(false)
    );
    assert_eq!(
        set.receipt(failed, Receipt::Success, 0),
        Disposition::Quarantined
    );
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
    assert_eq!(
        set.quarantined(TASK),
        vec![QuarantinedMember {
            id: id(1),
            since_us: 0,
            reason: QuarantineReason::SuccessWithoutDeviceSuccess
        }]
    );
    assert_eq!(collect(&mut k, failed), Status::Failed);

    // The device accepted the start and has not reported: same.
    let started = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((9, 1)), Status::Running));
    assert_eq!(
        set.receipt(started, Receipt::Success, 0),
        Disposition::Quarantined
    );
    // The late device report finds nothing left to record.
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(collect(&mut k, started), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
    assert_eq!(set.quarantined(TASK).len(), 2);

    // Device success and host Success together consume.
    page.show(2, 1, vec![member(1, 4), member(2, 9), member(3, 14)]);
    let good = queue(&mut k, a, &set, TASK, 1);
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (Some((14, 1)), Status::Success));
    assert_eq!(
        set.receipt(good, Receipt::Success, 1),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, good), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 1);

    // The host can still decide the quarantined ones either way.
    assert_eq!(
        set.resolve_quarantine(TASK, id(1), Resolution::Released, 1),
        Disposition::Released
    );
    assert_eq!(
        set.resolve_quarantine(TASK, id(2), Resolution::Consumed, 1),
        Disposition::Consumed
    );
    assert_eq!(set.ledger_stats(TASK).consumed, 2);
    assert!(set.quarantined(TASK).is_empty());
}

#[test]
fn a_previous_scene_cannot_be_settled_into_the_current_one() {
    let (mut k, [a, _]) = fixture();
    let (mut k2, [b, _]) = fixture();
    let (mut k3, [c, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 9), member(3, 14)]);
    let in_flight = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    let reported = queue(&mut k2, b, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (Some((9, 1)), Status::Success));
    let abandoned = queue(&mut k3, c, &set, TASK, 0);
    let (at, ticket3, status) = dispatch(&mut k3, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((14, 1)), Status::Running));

    // The scene changes while all three are open.
    page.show_in(1, 2, 2, 1, vec![member(1, 4), member(2, 9), member(3, 14)]);
    assert!(set.refresh(1));
    let stats = set.ledger_stats(TASK);
    assert_eq!((stats.consumed, stats.quarantined, stats.held), (0, 0, 0));

    // Receipts for the old scene record nothing and say so.
    assert_eq!(
        set.receipt(reported, Receipt::Success, 1),
        Disposition::Stale
    );
    assert_eq!(
        set.receipt(in_flight, Receipt::Failure, 1),
        Disposition::Stale
    );
    // A timeout of the old scene is not a quarantine of the current one.
    assert_eq!(
        set.sweep(101),
        Swept {
            released: 0,
            quarantined: 0,
            stale: 1,
            tasks: 0
        }
    );
    assert_eq!(
        set.receipt(abandoned, Receipt::Uncertain, 101),
        Disposition::Unknown
    );
    assert_eq!(set.ledger_stats(TASK), LedgerStats::default());
    assert!(set.quarantined(TASK).is_empty());
    k.job_done(ticket, true, 101).unwrap();
    k3.job_done(ticket3, true, 101).unwrap();
    assert_eq!(collect(&mut k, in_flight), Status::Success);
    assert_eq!(collect(&mut k2, reported), Status::Success);
    assert_eq!(collect(&mut k3, abandoned), Status::Success);

    // The new scene serves the same identities again.
    let fresh = queue(&mut k, a, &set, TASK, 101);
    let (at, _, status) = dispatch(&mut k, 101, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(fresh, Receipt::Success, 101),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fresh), Status::Success);
}

#[test]
fn a_lease_that_timed_out_is_neither_started_nor_settled() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 9)]);

    // The clock passes the lease TTL between the reservation and the device start.
    let late = queue(&mut k, a, &set, TASK, 0);
    let mut ticks = [0u64, 150, 150, 150].into_iter();
    let mut at = None;
    let (_, status) = k
        .dispatch_next(
            || ticks.next().unwrap_or(150),
            |_, job, _| {
                if let Action::Click { x, y } = &job.action {
                    at = Some((*x, *y));
                }
                Submission::Complete
            },
        )
        .unwrap()
        .expect("a queued round");
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, late), Status::ConditionFailed);
    assert_eq!(set.reservation(late), None);
    assert_eq!(set.ledger_stats(TASK).held, 0);

    // A receipt after the lease TTL follows the timeout rule, whatever it says.
    let failed = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Failed);
    assert_eq!((at, status), (Some((4, 1)), Status::Failed));
    assert_eq!(collect(&mut k, failed), Status::Failed);
    assert_eq!(
        set.receipt(failed, Receipt::Success, 150),
        Disposition::Released
    );
    assert_eq!(set.reservation(failed), None);

    let started = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    assert_eq!(
        set.receipt(started, Receipt::Success, 150),
        Disposition::Quarantined
    );
    assert_eq!(
        set.quarantined(TASK),
        vec![QuarantinedMember {
            id: id(1),
            since_us: 150,
            reason: QuarantineReason::NoDeviceReport
        }]
    );
    k.job_done(ticket, true, 150).unwrap();
    assert_eq!(collect(&mut k, started), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 0);

    page.show(2, 150, vec![member(3, 14)]);
    let reported = queue(&mut k, a, &set, TASK, 150);
    let (at, _, status) = dispatch(&mut k, 150, Submission::Complete);
    assert_eq!((at, status), (Some((14, 1)), Status::Success));
    assert_eq!(collect(&mut k, reported), Status::Success);
    assert_eq!(
        set.receipt(reported, Receipt::Success, 250),
        Disposition::Quarantined
    );
    assert_eq!(
        set.quarantined(TASK),
        vec![
            QuarantinedMember {
                id: id(1),
                since_us: 150,
                reason: QuarantineReason::NoDeviceReport
            },
            QuarantinedMember {
                id: id(3),
                since_us: 250,
                reason: QuarantineReason::Unconfirmed
            },
        ]
    );
}

#[test]
fn device_reports_and_drops_never_wait_for_the_ledger() {
    let (mut k, [a, _]) = fixture();
    let (mut k2, [b, _]) = fixture();
    let page = Page::default();
    let block = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let source = {
        let block = block.clone();
        let cell = page.0.clone();
        move |_| {
            if block.load(Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            cell.lock().unwrap().clone()
        }
    };
    let set = Arc::new(
        TargetSet::with_source(Roi::new(0, 0, 100, 100).unwrap(), 1_000, source, limits()).unwrap(),
    );
    page.show(1, 0, vec![member(1, 4), member(2, 9)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    let second = queue(&mut k2, b, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((9, 1)), Status::Running));

    // Another thread holds the ledger inside the source.
    block.store(true, Ordering::SeqCst);
    let holder = {
        let set = set.clone();
        std::thread::spawn(move || set.refresh(0))
    };
    entered_rx.recv().unwrap();
    assert_eq!(set.unconfirmed_leases(), 0);
    // The device report does not wait for the ledger.
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(collect(&mut k, first), Status::Success);
    assert_eq!(set.unconfirmed_leases(), 1);
    // Neither does dropping a kernel with an unreported lease.
    drop(k2);
    assert_eq!(set.unconfirmed_leases(), 2);
    release_tx.send(()).unwrap();
    assert!(holder.join().unwrap());
    block.store(false, Ordering::SeqCst);

    // Both reservations stayed unconfirmed and follow the timeout rule.
    assert_eq!(
        set.reservation(first).unwrap().state,
        ReservationState::Started
    );
    assert_eq!(
        set.reservation(second).unwrap().state,
        ReservationState::Started
    );
    assert_eq!(
        set.sweep(101),
        Swept {
            released: 0,
            quarantined: 2,
            stale: 0,
            tasks: 0
        }
    );
    assert_eq!(
        set.quarantined(TASK),
        vec![
            QuarantinedMember {
                id: id(1),
                since_us: 101,
                reason: QuarantineReason::NoDeviceReport
            },
            QuarantinedMember {
                id: id(2),
                since_us: 101,
                reason: QuarantineReason::NoDeviceReport
            },
        ]
    );
}

#[test]
fn an_idle_key_keeps_its_consumed_members_while_anything_is_undecided() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            lease_ttl_us: 1_000_000,
            ..limits()
        },
    );
    page.show(1, 0, vec![member(1, 4), member(2, 9)]);
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, first), Status::Success);

    // A long confirmation window: member 2 is in flight while the key goes idle.
    page.show(2, 1, vec![member(1, 4), member(2, 9)]);
    let second = queue(&mut k, a, &set, TASK, 1);
    let (at, ticket, status) = dispatch(&mut k, 1, Submission::InFlight);
    assert_eq!((at, status), (Some((9, 1)), Status::Running));
    assert_eq!(set.sweep(11_000), Swept::default());
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
    // The reservation settles inside the idle window: nothing is recycled yet.
    k.job_done(ticket, false, 2).unwrap();
    assert_eq!(
        set.receipt(second, Receipt::Failure, 2),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, second), Status::Failed);
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
    // Nothing undecided: the idle TTL recycles.
    assert_eq!(set.sweep(21_000).tasks, 1);
    assert_eq!(set.ledger_stats(TASK).consumed, 0);

    // A quarantined member pins the key as well.
    page.show(3, 21_000, vec![member(1, 4), member(2, 9)]);
    let third = queue(&mut k, a, &set, TASK, 21_000);
    let (at, _, status) = dispatch(&mut k, 21_000, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(third, Receipt::Success, 21_000),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, third), Status::Success);
    let fourth = queue(&mut k, a, &set, TASK, 21_000);
    let (at, _, status) = dispatch(&mut k, 21_000, Submission::Complete);
    assert_eq!((at, status), (Some((9, 1)), Status::Success));
    assert_eq!(
        set.receipt(fourth, Receipt::Uncertain, 21_000),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, fourth), Status::Success);
    assert_eq!(set.sweep(40_000), Swept::default());
    assert_eq!(set.ledger_stats(TASK).consumed, 1);
    assert!(!set.confirm_task(TASK, 40_000));
    assert_eq!(
        set.resolve_quarantine(TASK, id(2), Resolution::Released, 40_000),
        Disposition::Released
    );
    // With nothing undecided the idle TTL applies at once, so there is nothing
    // left to release.
    assert!(!set.confirm_task(TASK, 40_000));
    page.show(4, 40_000, vec![member(1, 4), member(2, 9)]);
    let fifth = queue(&mut k, a, &set, TASK, 40_000);
    let (at, _, status) = dispatch(&mut k, 40_000, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(fifth, Receipt::Success, 40_000),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, fifth), Status::Success);
    assert!(set.confirm_task(TASK, 40_000));

    // A key with nothing to release is not a confirmed task either.
    let sixth = queue(&mut k, a, &set, TASK, 40_000);
    let (at, _, status) = dispatch(&mut k, 40_000, Submission::Failed);
    assert_eq!((at, status), (Some((4, 1)), Status::Failed));
    assert_eq!(
        set.receipt(sixth, Receipt::Failure, 40_000),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, sixth), Status::Failed);
    assert!(!set.confirm_task(TASK, 40_000));
}

#[test]
fn quarantined_members_are_listed_with_time_and_reason() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    let all = vec![member(1, 4), member(2, 9), member(3, 14)];
    assert!(set.quarantined(TASK).is_empty());
    page.show(1, 0, all.clone());
    let first = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(first, Receipt::Uncertain, 0),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, first), Status::Success);
    page.show(2, 5, all.clone());
    let second = queue(&mut k, a, &set, TASK, 5);
    let (at, _, status) = dispatch(&mut k, 5, Submission::Complete);
    assert_eq!((at, status), (Some((9, 1)), Status::Success));
    assert_eq!(
        set.receipt(second, Receipt::Uncertain, 5),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, second), Status::Success);
    assert_eq!(
        set.quarantined(TASK),
        vec![
            QuarantinedMember {
                id: id(1),
                since_us: 0,
                reason: QuarantineReason::Uncertain
            },
            QuarantinedMember {
                id: id(2),
                since_us: 5,
                reason: QuarantineReason::Uncertain
            },
        ]
    );

    // A device success the host never confirmed joins the list at its timeout.
    page.show(3, 10, all);
    let third = queue(&mut k, a, &set, TASK, 10);
    let (at, _, status) = dispatch(&mut k, 10, Submission::Complete);
    assert_eq!((at, status), (Some((14, 1)), Status::Success));
    assert_eq!(collect(&mut k, third), Status::Success);
    assert_eq!(
        set.sweep(110),
        Swept {
            released: 0,
            quarantined: 1,
            stale: 0,
            tasks: 0
        }
    );
    assert_eq!(
        set.quarantined(TASK),
        vec![
            QuarantinedMember {
                id: id(1),
                since_us: 0,
                reason: QuarantineReason::Uncertain
            },
            QuarantinedMember {
                id: id(2),
                since_us: 5,
                reason: QuarantineReason::Uncertain
            },
            QuarantinedMember {
                id: id(3),
                since_us: 110,
                reason: QuarantineReason::Unconfirmed
            },
        ]
    );
    // Another key is not listed, an unknown identity changes nothing, and a
    // disposed member leaves the list.
    assert!(set.quarantined(OTHER).is_empty());
    assert_eq!(
        set.resolve_quarantine(TASK, id(4), Resolution::Released, 110),
        Disposition::Unknown
    );
    assert_eq!(
        set.resolve_quarantine(TASK, id(2), Resolution::Released, 110),
        Disposition::Released
    );
    assert_eq!(set.quarantined(TASK).len(), 2);
}

#[test]
fn eviction_follows_activity_entry_time_and_key() {
    // Each replay builds a fresh ledger, which hashes in its own order: the
    // victim must not depend on it.
    for _ in 0..20 {
        let (mut k, [a, _]) = fixture();
        let page = Page::default();
        let set = dynamic_set(
            &page,
            LedgerLimits {
                task_limit: 2,
                ..limits()
            },
        );
        page.show(1, 0, vec![member(1, 4), member(2, 9)]);
        // Both keys entered and were last active at the same time.
        for task in [TASK, OTHER] {
            let s = queue(&mut k, a, &set, task, 0);
            let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
            assert_eq!((at, status), (Some((4, 1)), Status::Success));
            assert_eq!(set.receipt(s, Receipt::Success, 0), Disposition::Consumed);
            assert_eq!(collect(&mut k, s), Status::Success);
        }
        // A third key evicts the smaller key of the tie.
        page.show(2, 1, vec![member(1, 4), member(2, 9)]);
        let third = queue(&mut k, a, &set, ELSEWHERE, 1);
        let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
        assert_eq!((at, status), (Some((4, 1)), Status::Success));
        assert_eq!(set.ledger_stats(TASK).consumed, 0);
        assert_eq!(set.ledger_stats(OTHER).consumed, 1);
        assert_eq!(
            set.receipt(third, Receipt::Failure, 1),
            Disposition::Released
        );
        assert_eq!(collect(&mut k, third), Status::Success);
    }

    // Same activity, different entry time: the earlier entry goes first.
    for _ in 0..20 {
        let (mut k, [a, _]) = fixture();
        let page = Page::default();
        let set = dynamic_set(
            &page,
            LedgerLimits {
                task_limit: 2,
                ..limits()
            },
        );
        page.show(1, 0, vec![member(1, 4)]);
        let early = queue(&mut k, a, &set, TASK, 0);
        let (at, _, status) = dispatch(&mut k, 0, Submission::Failed);
        assert_eq!((at, status), (Some((4, 1)), Status::Failed));
        assert_eq!(
            set.receipt(early, Receipt::Failure, 0),
            Disposition::Released
        );
        assert_eq!(collect(&mut k, early), Status::Failed);
        page.show(2, 5, vec![member(1, 4), member(2, 9)]);
        let late = queue(&mut k, a, &set, OTHER, 5);
        let (at, _, status) = dispatch(&mut k, 5, Submission::Complete);
        assert_eq!((at, status), (Some((4, 1)), Status::Success));
        assert_eq!(
            set.receipt(late, Receipt::Success, 5),
            Disposition::Consumed
        );
        assert_eq!(collect(&mut k, late), Status::Success);
        let again = queue(&mut k, a, &set, TASK, 5);
        let (at, _, status) = dispatch(&mut k, 5, Submission::Complete);
        assert_eq!((at, status), (Some((4, 1)), Status::Success));
        assert_eq!(
            set.receipt(again, Receipt::Success, 5),
            Disposition::Consumed
        );
        assert_eq!(collect(&mut k, again), Status::Success);
        page.show(3, 6, vec![member(1, 4), member(2, 9), member(3, 14)]);
        let third = queue(&mut k, a, &set, ELSEWHERE, 6);
        let (at, _, status) = dispatch(&mut k, 6, Submission::Complete);
        assert_eq!((at, status), (Some((4, 1)), Status::Success));
        assert_eq!(set.ledger_stats(TASK).consumed, 0);
        assert_eq!(set.ledger_stats(OTHER).consumed, 1);
        assert_eq!(
            set.receipt(third, Receipt::Failure, 6),
            Disposition::Released
        );
        assert_eq!(collect(&mut k, third), Status::Success);
    }
}

#[test]
fn the_oldest_consumed_member_is_forgotten_without_any_gap() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            consumed_limit: 2,
            ..limits()
        },
    );
    let all = vec![member(1, 11), member(2, 12), member(3, 13)];
    // Every member is present in every observation, so nothing is forgotten by
    // the gap rule: only the limit can free a consumed member.
    for (i, x) in [11, 12, 13].into_iter().enumerate() {
        let now = i as u64;
        page.show(i as u64 + 1, now, all.clone());
        let s = queue(&mut k, a, &set, TASK, now);
        let (at, _, status) = dispatch(&mut k, now, Submission::Complete);
        assert_eq!((at, status), (Some((x, 1)), Status::Success));
        assert_eq!(set.receipt(s, Receipt::Success, now), Disposition::Consumed);
        assert_eq!(collect(&mut k, s), Status::Success);
    }
    assert_eq!(set.ledger_stats(TASK).consumed, 2);
    page.show(4, 3, all.clone());
    let s = queue(&mut k, a, &set, TASK, 3);
    let (at, _, status) = dispatch(&mut k, 3, Submission::Complete);
    assert_eq!((at, status), (Some((11, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 3), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);
    // Member 1 is back, member 2 was forgotten in turn, member 3 is still consumed.
    page.show(5, 4, all);
    let s = queue(&mut k, a, &set, TASK, 4);
    let (at, _, status) = dispatch(&mut k, 4, Submission::Complete);
    assert_eq!((at, status), (Some((12, 1)), Status::Success));
    assert_eq!(set.receipt(s, Receipt::Success, 4), Disposition::Consumed);
    assert_eq!(collect(&mut k, s), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 2);
}

#[test]
fn observations_age_out_and_the_member_count_is_capped() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4)]);
    // Exactly at the age limit is still fresh.
    let s = queue(&mut k, a, &set, TASK, 1_000);
    let (at, _, status) = dispatch(&mut k, 1_000, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(s, Receipt::Failure, 1_000),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, s), Status::Success);
    // One microsecond older is not.
    let s = queue(&mut k, a, &set, TASK, 1_001);
    let (at, _, status) = dispatch(&mut k, 1_001, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    // An observation from the future is not served either.
    page.show(2, 5_000, vec![member(1, 4)]);
    let s = queue(&mut k, a, &set, TASK, 1_001);
    let (at, _, status) = dispatch(&mut k, 1_001, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    // 256 members are accepted, 257 are malformed.
    page.show(3, 5_000, crowd(256));
    let s = queue(&mut k, a, &set, TASK, 5_000);
    let (at, _, status) = dispatch(&mut k, 5_000, Submission::Complete);
    assert_eq!((at, status), (Some((0, 1)), Status::Success));
    assert_eq!(
        set.receipt(s, Receipt::Failure, 5_000),
        Disposition::Released
    );
    assert_eq!(collect(&mut k, s), Status::Success);
    page.show(4, 5_001, crowd(257));
    let s = queue(&mut k, a, &set, TASK, 5_001);
    let (at, _, status) = dispatch(&mut k, 5_001, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, s), Status::ConditionFailed);
    assert_eq!(set.snapshot().unwrap().version, 3);
}

#[test]
fn in_flight_reservations_count_toward_quarantine_and_pin_their_key() {
    // One quarantined member plus one in flight fill a quarantine of two.
    let (mut k, [a, _]) = fixture();
    let (mut k2, [b, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            quarantine_limit: 2,
            ..limits()
        },
    );
    page.show(1, 0, vec![member(1, 4), member(2, 9), member(3, 14)]);
    let s = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(s, Receipt::Uncertain, 0),
        Disposition::Quarantined
    );
    assert_eq!(collect(&mut k, s), Status::Success);
    let held = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((9, 1)), Status::Running));
    let refused = queue(&mut k2, b, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k2, refused), Status::ConditionFailed);
    // The in-flight reservation can still be settled.
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(
        set.receipt(held, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, held), Status::Success);

    // A key with an in-flight reservation is never evicted.
    let (mut k, [a, _]) = fixture();
    let (mut k2, [b, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(
        &page,
        LedgerLimits {
            task_limit: 1,
            ..limits()
        },
    );
    page.show(1, 0, vec![member(1, 4)]);
    let held = queue(&mut k, a, &set, TASK, 0);
    let (at, ticket, status) = dispatch(&mut k, 0, Submission::InFlight);
    assert_eq!((at, status), (Some((4, 1)), Status::Running));
    let refused = queue(&mut k2, b, &set, OTHER, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k2, refused), Status::ConditionFailed);
    // Once settled, the idle key makes room.
    k.job_done(ticket, true, 0).unwrap();
    assert_eq!(
        set.receipt(held, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, held), Status::Success);
    let other = queue(&mut k2, b, &set, OTHER, 0);
    let (at, _, status) = dispatch(&mut k2, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(other, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k2, other), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 0);
    assert_eq!(set.ledger_stats(OTHER).consumed, 1);
}

#[test]
fn grant_filters_restrict_selection_with_the_observation_version_and_share_the_ledger() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 9), hidden(3, 14)]);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let filtered = set.grant_where(a, move |candidate, version| {
        recorded
            .lock()
            .unwrap()
            .push((candidate.id.object, version));
        candidate.id.object == 2
    });
    let turn = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let first = k
        .program_any_click_dynamic(turn, &filtered, TASK, 0, |_, _| true)
        .unwrap();
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!(
        (at, status),
        (Some((9, 1)), Status::Success),
        "the filter skips member 1 and chooses member 2"
    );
    assert_eq!(
        set.receipt(first, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, first), Status::Success);

    let seen = calls.lock().unwrap().clone();
    assert!(
        seen.contains(&(1, 1)) && seen.contains(&(2, 1)),
        "visible candidates are filtered at version 1: {seen:?}"
    );
    assert_eq!(
        seen.last(),
        Some(&(2, 1)),
        "submit rechecks the admitted member at the latest version: {seen:?}"
    );
    assert!(
        seen.iter()
            .all(|&(object, version)| object != 3 && version == 1),
        "hidden members are not offered: {seen:?}"
    );

    // A plain grant on the same set and task key shares one ledger: the
    // filtered grant consumed member 2, so the next round takes member 1.
    let second = queue(&mut k, a, &set, TASK, 0);
    let (at, _, status) = dispatch(&mut k, 0, Submission::Complete);
    assert_eq!((at, status), (Some((4, 1)), Status::Success));
    assert_eq!(
        set.receipt(second, Receipt::Success, 0),
        Disposition::Consumed
    );
    assert_eq!(collect(&mut k, second), Status::Success);
    assert_eq!(set.ledger_stats(TASK).consumed, 2);
    assert_eq!(
        set.snapshot().unwrap().members,
        vec![member(1, 4), member(2, 9), hidden(3, 14)]
    );
}

#[test]
fn grant_filters_are_rechecked_against_the_freshest_observation_before_submit() {
    let (mut k, [a, _]) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(1, 0, vec![member(1, 4), member(2, 9)]);
    let grant = set.grant_where(a, |candidate, version| {
        version == 1 && candidate.id.object == 2
    });
    let turn = k.trigger(a, Event::External, 0, || panic!()).unwrap();
    let fresh_page = page.clone();
    let stream = k
        .program_any_click_dynamic(turn, &grant, TASK, 0, move |candidate, version| {
            assert_eq!(
                (candidate.id.object, version),
                (2, 1),
                "check sees the reservation observation"
            );
            // The same member stays visible in place, but a newer observation
            // arrives before submit. The version-1 selector must not survive it.
            fresh_page.show(2, 1, vec![member(1, 4), member(2, 9)]);
            true
        })
        .unwrap();
    let (at, _, status) = dispatch(&mut k, 1, Submission::Complete);
    assert_eq!((at, status), (None, Status::ConditionFailed));
    assert_eq!(collect(&mut k, stream), Status::ConditionFailed);
    assert_eq!(set.snapshot().unwrap().version, 2);
}

#[test]
fn observation_watermarks_reject_rewinds_and_changed_repeated_versions() {
    let page = Page::default();
    let set = dynamic_set(&page, limits());
    page.show(2, 10, vec![member(1, 20)]);
    assert!(set.refresh(10));
    let baseline = set.snapshot().unwrap();
    assert_eq!((baseline.version, baseline.captured_us), (2, 10));

    // An identical repeated version is idempotent.
    assert!(set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);

    // A repeated version with a changed capture time, member or scene is refused.
    page.show(2, 11, vec![member(1, 20)]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);
    page.show(2, 10, vec![member(1, 21)]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);
    let other = Member {
        id: Identity {
            namespace: 2,
            ..id(1)
        },
        ..member(1, 20)
    };
    page.show_in(2, 1, 2, 10, vec![other]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);

    // Capture time and version never rewind, including across a scene switch.
    page.show(3, 9, vec![member(1, 20)]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);
    page.show_in(2, 1, 1, 10, vec![other]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), baseline);

    // A newer version in a new scene is accepted; its watermarks stay monotonic.
    page.show_in(2, 1, 3, 10, vec![other]);
    assert!(set.refresh(10));
    let switched = set.snapshot().unwrap();
    assert_eq!(
        (switched.scene, switched.version, switched.captured_us),
        (
            Scene {
                namespace: 2,
                epoch: 1
            },
            3,
            10
        )
    );
    page.show_in(2, 1, 4, 9, vec![other]);
    assert!(!set.refresh(10));
    assert_eq!(set.snapshot().unwrap(), switched);
    page.show_in(2, 1, 0, 11, vec![other]);
    assert!(!set.refresh(11));
    assert_eq!(set.snapshot().unwrap(), switched);
}
