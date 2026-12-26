//! Explicit closed-set resource classes beyond what an operation requires
//! become coarse kernel class leases. These tests drive the scheduler alone:
//! they prove a class lease conflicts only with its own shared face, is
//! granted atomically with the action claim, keeps waiting order / after, and
//! is released by completion, failure, veto and abandoned streams.

use hyperreactor_kernel::{Kernel, Rights, entries::Builtin, tools::*};

const CLICK: &str = r#"{"action":{"click":{"x":1,"y":2}}}"#;
const CLICK_VOICE: &str =
    r#"{"action":{"click":{"x":1,"y":2}},"extra_resources":["voice"]}"#;
const CLICK_VIEW: &str =
    r#"{"action":{"click":{"x":1,"y":2}},"extra_resources":["view"]}"#;
const CLICK_VOICE_VIRTUAL: &str =
    r#"{"action":{"click":{"x":1,"y":2}},"extra_resources":["voice","virtual"]}"#;
const SPEAK: &str = r#"{"action":{"speak":{"text":"hi"}}}"#;
const SPEAK_HID: &str =
    r#"{"action":{"speak":{"text":"hi"}},"extra_resources":["hid"]}"#;
const SPEAK_HUD: &str =
    r#"{"action":{"speak":{"text":"hi"}},"extra_resources":["hud"]}"#;
const SPEAK_VIRTUAL: &str =
    r#"{"action":{"speak":{"text":"hi"}},"extra_resources":["virtual"]}"#;
const SPEAK_VIEW: &str =
    r#"{"action":{"speak":{"text":"hi"}},"extra_resources":["view"]}"#;
const DISPLAY: &str = r#"{"action":{"display":{"text":"ok"}}}"#;
const DISPLAY_VOICE: &str =
    r#"{"action":{"display":{"text":"ok"}},"extra_resources":["voice"]}"#;
const ANNOUNCE: &str = r#"{"action":{"announce":{"text":"hi"}}}"#;
const CAPTURE: &str = r#"{"action":"capture"}"#;
const CAPTURE_HUD: &str = r#"{"action":"capture","extra_resources":["hud"]}"#;
const CAPTURE_VIRTUAL: &str = r#"{"action":"capture","extra_resources":["virtual"]}"#;
const MOVE: &str = r#"{"action":{"move":{"x":1,"y":2}}}"#;
const PRESS: &str = r#"{"action":{"press":{"code":65}}}"#;
const VIRTUAL5: &str =
    r#"{"action":{"virtual_click":{"window":5,"x":1,"y":2}}}"#;
const VIRTUAL6: &str =
    r#"{"action":{"virtual_click":{"window":6,"x":1,"y":2}}}"#;

fn start_with(k: &mut Kernel, slot: usize) -> (hyperreactor_kernel::Handle, Stream) {
    let h = k.register(slot, Rights::ALL).unwrap();
    let turn = k.dispatch(h).unwrap();
    let s = k.open_stream(turn, 0).unwrap();
    (h, s)
}

fn start(k: &mut Kernel, slot: usize) -> Stream {
    start_with(k, slot).1
}

fn enqueue(k: &mut Kernel, s: Stream, id: u32, cmd: &str, now: u64) {
    k.tool_chunk(s, id, cmd.as_bytes(), true, now).unwrap();
}

/// Two streams are enqueued in this order. The first is granted; the second
/// is then grantable in the same instant iff its demand does not conflict.
fn both_start_in_order(first: &str, second: &str) -> bool {
    let mut k = Kernel::new(2);
    let a = start(&mut k, 0);
    let b = start(&mut k, 1);
    enqueue(&mut k, a, 1, first, 1);
    enqueue(&mut k, b, 1, second, 1);
    let held = k.next_job(1).unwrap().expect("the first effect is grantable");
    assert_eq!(held.ticket.stream(), a);
    let next = k.next_job(1).unwrap();
    if let Some(job) = &next {
        assert_eq!(job.ticket.stream(), b);
    }
    next.is_some()
}

#[test]
fn extra_class_leases_conflict_only_with_their_own_shared_face() {
    let parallel = [
        // Existing claims stay intact: a plain click and a plain speak, and
        // the two output channels, still run side by side.
        (CLICK, SPEAK),
        (SPEAK, DISPLAY),
        // An explicit class only excludes the face it names.
        (CLICK_VOICE, DISPLAY),
        (CLICK_VOICE, CAPTURE),
        (CLICK_VOICE, VIRTUAL5),
        (CLICK_VIEW, SPEAK),
        (CLICK_VIEW, DISPLAY),
        (DISPLAY_VOICE, VIRTUAL5),
        (SPEAK_HID, DISPLAY),
        (SPEAK_HID, VIRTUAL5),
        (SPEAK_HUD, CAPTURE),
        (SPEAK_HUD, VIRTUAL5),
        (SPEAK_VIRTUAL, CAPTURE),
        (CAPTURE_HUD, SPEAK_VIRTUAL),
    ];
    for (first, second) in parallel {
        assert!(
            both_start_in_order(first, second),
            "must run in parallel: {first} + {second}"
        );
        assert!(
            both_start_in_order(second, first),
            "must run in parallel: {second} + {first}"
        );
    }
    let serial = [
        // Explicit voice on a click meets speak and announce (their output
        // claims carry the voice bit), not display or capture.
        (CLICK_VOICE, SPEAK),
        (CLICK_VOICE, ANNOUNCE),
        (DISPLAY_VOICE, SPEAK),
        // Explicit hud meets display/announce, not a view-only capture.
        (SPEAK_HUD, DISPLAY),
        (SPEAK_HUD, ANNOUNCE),
        (SPEAK_VIEW, CAPTURE),
        // Same class leases exclude each other even when the base claims
        // do not meet.
        (CAPTURE_HUD, SPEAK_HUD),
        (CAPTURE_VIRTUAL, SPEAK_VIRTUAL),
        // Explicit virtual is the whole virtual face, any window.
        (SPEAK_VIRTUAL, VIRTUAL5),
        (VIRTUAL5, SPEAK_VIRTUAL),
        // Explicit hid meets every non-output, non-virtual action claim.
        (SPEAK_HID, CLICK),
        (SPEAK_HID, MOVE),
        (SPEAK_HID, PRESS),
        // Explicit view meets capture.
        (CLICK_VIEW, CAPTURE),
    ];
    for (first, second) in serial {
        assert!(
            !both_start_in_order(first, second),
            "must serialize: {first} + {second}"
        );
        assert!(
            !both_start_in_order(second, first),
            "must serialize: {second} + {first}"
        );
    }
}

#[test]
fn explicit_voice_click_serializes_with_speak_and_plain_click_stays_parallel() {
    let mut k = Kernel::new(2);
    let click = start(&mut k, 0);
    let speak = start(&mut k, 1);
    enqueue(&mut k, click, 1, CLICK_VOICE, 1);
    enqueue(&mut k, speak, 1, SPEAK, 1);
    let first = k.next_job(1).unwrap().unwrap();
    assert_eq!(first.ticket.stream(), click);
    assert!(matches!(&first.action, Action::Click { .. }));
    assert_eq!(k.status(speak, 1), Some(Status::Waiting));
    assert!(
        k.next_job(1).unwrap().is_none(),
        "the explicit voice class excludes speak while the click is running"
    );
    k.job_done(first.ticket, true, 2).unwrap();
    let second = k.next_job(2).unwrap().unwrap();
    assert_eq!(second.ticket.stream(), speak);
    k.job_done(second.ticket, true, 3).unwrap();
    assert_eq!(k.status(click, 1), Some(Status::Success));
    assert_eq!(k.status(speak, 1), Some(Status::Success));

    // The control: without the explicit class the existing claims let both
    // run at once. Nothing coarse was added to a plain click.
    let mut k = Kernel::new(2);
    let click = start(&mut k, 0);
    let speak = start(&mut k, 1);
    enqueue(&mut k, click, 1, CLICK, 1);
    enqueue(&mut k, speak, 1, SPEAK, 1);
    let first = k.next_job(1).unwrap().unwrap();
    let second = k.next_job(1).unwrap().unwrap();
    assert_eq!((first.ticket.stream(), first.ticket.id()), (click, 1));
    assert_eq!((second.ticket.stream(), second.ticket.id()), (speak, 1));
    k.job_done(first.ticket, true, 2).unwrap();
    k.job_done(second.ticket, true, 3).unwrap();
}

#[test]
fn one_effect_gets_all_its_extra_classes_atomically() {
    let mut k = Kernel::new(5);
    let holder = start(&mut k, 0);
    let candidate = start(&mut k, 1);
    let probe = start(&mut k, 2);
    enqueue(&mut k, holder, 1, SPEAK, 1);
    enqueue(&mut k, candidate, 1, CLICK_VOICE_VIRTUAL, 1);
    enqueue(&mut k, probe, 1, VIRTUAL5, 1);

    let speak = k.next_job(1).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), holder);
    // Voice is busy. The candidate wants voice AND virtual, so it must hold
    // none of them: a virtual-only action still goes out.
    let virtual5 = k.next_job(1).unwrap().unwrap();
    assert_eq!(virtual5.ticket.stream(), probe);
    assert_eq!(k.status(candidate, 1), Some(Status::Waiting));
    assert!(k.next_job(1).unwrap().is_none());
    k.job_done(virtual5.ticket, true, 2).unwrap();
    assert!(
        k.next_job(2).unwrap().is_none(),
        "the waiting candidate must not hold virtual while voice is unavailable"
    );
    k.job_done(speak.ticket, true, 3).unwrap();
    let click = k.next_job(3).unwrap().unwrap();
    assert_eq!(click.ticket.stream(), candidate);

    // Once granted it holds voice AND the whole virtual class: a different
    // virtual window and an ordinary speak both wait for its acknowledgement.
    let virtual6_stream = start(&mut k, 3);
    let other_speak = start(&mut k, 4);
    enqueue(&mut k, virtual6_stream, 1, VIRTUAL6, 3);
    enqueue(&mut k, other_speak, 1, SPEAK, 3);
    assert!(k.next_job(3).unwrap().is_none());
    assert_eq!(k.status(virtual6_stream, 1), Some(Status::Waiting));
    assert_eq!(k.status(other_speak, 1), Some(Status::Waiting));
    k.job_done(click.ticket, true, 4).unwrap();
    let virtual6 = k.next_job(4).unwrap().unwrap();
    assert_eq!(virtual6.ticket.stream(), virtual6_stream);
    let next = k.next_job(4).unwrap().unwrap();
    assert_eq!(next.ticket.stream(), other_speak);
    assert_ne!(virtual6.ticket.stream(), next.ticket.stream());
    k.job_done(virtual6.ticket, true, 5).unwrap();
    k.job_done(next.ticket, true, 6).unwrap();
}

#[test]
fn conflicting_waiters_keep_arrival_order_and_each_runs_once() {
    let mut k = Kernel::new(2);
    let a = start(&mut k, 0);
    let b = start(&mut k, 1);
    enqueue(&mut k, a, 1, CLICK_VOICE, 1);
    enqueue(&mut k, a, 2, SPEAK, 1);
    enqueue(&mut k, b, 1, CLICK_VOICE, 1);

    let mut tickets = Vec::new();
    let first = k.next_job(1).unwrap().unwrap();
    assert_eq!((first.ticket.stream(), first.ticket.id()), (a, 1));
    tickets.push(first.ticket);
    assert!(k.next_job(1).unwrap().is_none());
    k.job_done(first.ticket, true, 2).unwrap();

    // Same stream before a later round: the existing round/call order wins.
    let second = k.next_job(2).unwrap().unwrap();
    assert_eq!((second.ticket.stream(), second.ticket.id()), (a, 2));
    assert!(matches!(&second.action, Action::Speak { .. }));
    tickets.push(second.ticket);
    assert!(k.next_job(2).unwrap().is_none());
    k.job_done(second.ticket, true, 3).unwrap();

    let third = k.next_job(3).unwrap().unwrap();
    assert_eq!((third.ticket.stream(), third.ticket.id()), (b, 1));
    tickets.push(third.ticket);
    assert!(k.next_job(3).unwrap().is_none());
    k.job_done(third.ticket, true, 4).unwrap();
    assert!(k.next_job(4).unwrap().is_none());
    assert_eq!(tickets.len(), 3);
    assert_eq!(k.status(a, 1), Some(Status::Success));
    assert_eq!(k.status(a, 2), Some(Status::Success));
    assert_eq!(k.status(b, 1), Some(Status::Success));
}

#[test]
fn after_is_not_overtaken_by_a_grantable_extra_class() {
    const CHILD: &str = r#"{"after":[1],"action":{"click":{"x":1,"y":2}},"extra_resources":["voice"]}"#;
    let mut k = Kernel::new(2);
    let s = start(&mut k, 0);
    let other = start(&mut k, 1);
    enqueue(&mut k, s, 1, DISPLAY, 1);
    enqueue(&mut k, s, 2, CHILD, 1);
    enqueue(&mut k, other, 1, SPEAK, 1);

    let display = k.next_job(1).unwrap().unwrap();
    assert_eq!((display.ticket.stream(), display.ticket.id()), (s, 1));
    let speak = k.next_job(1).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), other);
    assert_eq!(k.status(s, 2), Some(Status::Waiting));
    assert!(k.next_job(1).unwrap().is_none());
    k.job_done(display.ticket, true, 2).unwrap();
    assert_eq!(
        k.status(s, 2),
        Some(Status::Waiting),
        "its predecessor succeeded, but speak still holds voice"
    );
    assert!(k.next_job(2).unwrap().is_none());
    k.job_done(speak.ticket, true, 3).unwrap();
    let child = k.next_job(3).unwrap().unwrap();
    assert_eq!((child.ticket.stream(), child.ticket.id()), (s, 2));
    k.job_done(child.ticket, true, 4).unwrap();
    assert_eq!(k.status(s, 2), Some(Status::Success));

    // A failed predecessor skips the child and releases the class at once.
    let mut k = Kernel::new(2);
    let s = start(&mut k, 0);
    let other = start(&mut k, 1);
    enqueue(&mut k, s, 1, DISPLAY, 1);
    enqueue(&mut k, s, 2, CHILD, 1);
    enqueue(&mut k, other, 1, SPEAK, 1);
    let display = k.next_job(1).unwrap().unwrap();
    let speak = k.next_job(1).unwrap().unwrap();
    k.job_done(display.ticket, false, 2).unwrap();
    assert!(k.next_job(2).unwrap().is_none());
    assert_eq!(k.status(s, 2), Some(Status::Skipped));
    k.job_done(speak.ticket, false, 3).unwrap();
    assert_eq!(k.status(other, 1), Some(Status::Failed));
}

#[test]
fn cancelled_or_revoked_waiters_hold_nothing_and_failures_release() {
    // A waiting call cancelled by abort holds no class lease.
    let mut k = Kernel::new(3);
    let holder = start(&mut k, 0);
    let (_, waiter) = start_with(&mut k, 1);
    let fresh = start(&mut k, 2);
    enqueue(&mut k, holder, 1, SPEAK, 1);
    enqueue(&mut k, waiter, 1, CLICK_VOICE, 1);
    let speak = k.next_job(1).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), holder);
    assert!(k.next_job(1).unwrap().is_none());
    k.abort_stream(waiter, 2).unwrap();
    assert_eq!(k.status(waiter, 1), Some(Status::Cancelled));
    k.job_done(speak.ticket, true, 3).unwrap();
    assert!(
        k.next_job(3).unwrap().is_none(),
        "a cancelled waiter leaves no class lease"
    );
    enqueue(&mut k, fresh, 1, SPEAK, 4);
    let again = k.next_job(4).unwrap().unwrap();
    assert_eq!(again.ticket.stream(), fresh);
    k.job_done(again.ticket, true, 5).unwrap();
}

#[test]
fn a_revoked_waiting_call_is_denied_without_leaking_its_class_lease() {
    let mut k = Kernel::new(3);
    let holder = start(&mut k, 0);
    let (waiter_handle, waiter) = start_with(&mut k, 1);
    let fresh = start(&mut k, 2);
    enqueue(&mut k, holder, 1, SPEAK, 1);
    enqueue(&mut k, waiter, 1, CLICK_VOICE, 1);
    let speak = k.next_job(1).unwrap().unwrap();
    assert!(k.revoke(None, waiter_handle, Rights::HID, |_, _, _| true));
    assert!(k.next_job(1).unwrap().is_none());
    assert_eq!(k.status(waiter, 1), Some(Status::Denied));
    k.job_done(speak.ticket, true, 2).unwrap();
    enqueue(&mut k, fresh, 1, SPEAK, 3);
    let job = k.next_job(3).unwrap().unwrap();
    assert_eq!(job.ticket.stream(), fresh);
    k.job_done(job.ticket, true, 4).unwrap();
}

#[test]
fn a_failed_holder_releases_its_extra_class_to_the_waiter() {
    let mut k = Kernel::new(2);
    let holder = start(&mut k, 0);
    let waiter = start(&mut k, 1);
    enqueue(&mut k, holder, 1, SPEAK, 1);
    enqueue(&mut k, waiter, 1, CLICK_VOICE, 1);
    let speak = k.next_job(1).unwrap().unwrap();
    assert!(k.next_job(1).unwrap().is_none());
    k.job_done(speak.ticket, false, 2).unwrap();
    assert_eq!(k.status(holder, 1), Some(Status::Failed));
    let click = k.next_job(2).unwrap().unwrap();
    assert_eq!(click.ticket.stream(), waiter);
    k.job_done(click.ticket, true, 3).unwrap();
    assert_eq!(k.status(waiter, 1), Some(Status::Success));
}

#[test]
fn a_guard_veto_releases_the_extra_classes_it_reserved() {
    let mut k = Kernel::new(3);
    let holder = start(&mut k, 0);
    enqueue(&mut k, holder, 1, SPEAK, 1);
    let h = k.register(1, Rights::ALL).unwrap();
    assert!(k.set_guard(h, Builtin::Click, |_, permit| permit.reject("veto")));
    let turn = k.dispatch(h).unwrap();
    let waiter = k.open_stream(turn, 0).unwrap();
    enqueue(&mut k, waiter, 1, CLICK_VOICE, 1);
    let speak = k.next_job(1).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), holder);
    let none = k
        .dispatch_next(|| 1, |_, _, _| unreachable!("voice is still held"))
        .unwrap();
    assert!(none.is_none());
    k.job_done(speak.ticket, true, 2).unwrap();
    let (ticket, state) = k
        .dispatch_next(|| 3, |_, _, _| unreachable!("the guard vetoes before the adapter"))
        .unwrap()
        .unwrap();
    assert_eq!(ticket.stream(), waiter);
    assert_eq!(state, Status::ConditionFailed);
    assert_eq!(k.status(waiter, 1), Some(Status::ConditionFailed));
    let fresh = start(&mut k, 2);
    enqueue(&mut k, fresh, 1, SPEAK, 4);
    let job = k.next_job(4).unwrap().unwrap();
    assert_eq!(job.ticket.stream(), fresh);
    k.job_done(job.ticket, true, 5).unwrap();
}

#[test]
fn abandoning_a_held_stream_releases_its_extra_class_lease() {
    let mut k = Kernel::new(2);
    let first = start(&mut k, 0);
    let other = start(&mut k, 1);
    enqueue(&mut k, first, 1, CLICK_VOICE, 1);
    enqueue(&mut k, other, 1, SPEAK, 1);
    let click = k.next_job(1).unwrap().unwrap();
    assert_eq!(click.ticket.stream(), first);
    assert!(k.next_job(1).unwrap().is_none());
    let _turn = k.take_stream_turn(first).unwrap();
    assert!(k.abandon_stream(first));
    let speak = k.next_job(2).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), other);
    k.job_done(speak.ticket, true, 3).unwrap();
    assert_eq!(k.status(other, 1), Some(Status::Success));
}

#[test]
fn errors_cancels_and_retries_leave_no_class_lease_behind() {
    const BAD: &str =
        r#"{"action":{"click":{"x":1,"y":2}},"extra_resources":["pointer"]}"#;
    let mut k = Kernel::new(3);
    let s = start(&mut k, 0);
    let other = start(&mut k, 1);
    let third = start(&mut k, 2);
    // Unknown extra class names fail closed; nothing is enqueued, so the
    // same call id can be retried with a valid declaration.
    assert_eq!(
        k.tool_chunk(s, 1, BAD.as_bytes(), true, 2),
        Err(Error::Invalid)
    );
    assert_eq!(k.status(s, 1), None);
    enqueue(&mut k, s, 1, CLICK_VOICE, 2);
    assert_eq!(
        k.tool_chunk(s, 1, CLICK_VOICE.as_bytes(), true, 2),
        Err(Error::Duplicate)
    );
    enqueue(&mut k, other, 1, SPEAK, 2);
    let click = k.next_job(2).unwrap().unwrap();
    assert_eq!(click.ticket.stream(), s);
    assert!(k.next_job(2).unwrap().is_none());
    // A clock rollback refuses the acknowledgement and keeps the lease; the
    // same ticket can still be acknowledged later and then releases it.
    assert_eq!(k.job_done(click.ticket, true, 1), Err(Error::Clock));
    assert!(k.valid_job(click.ticket));
    assert!(k.next_job(2).unwrap().is_none());
    k.job_done(click.ticket, true, 3).unwrap();
    let speak = k.next_job(3).unwrap().unwrap();
    assert_eq!(speak.ticket.stream(), other);
    // A failed holder releases its voice class; the dependent child is
    // skipped and a new explicit class caller runs.
    k.job_done(speak.ticket, false, 4).unwrap();
    const DEPENDENT: &str =
        r#"{"after":[1],"action":{"click":{"x":1,"y":2}},"extra_resources":["voice"]}"#;
    enqueue(&mut k, other, 2, DEPENDENT, 4);
    enqueue(&mut k, third, 1, CLICK_VOICE, 4);
    let last = k.next_job(4).unwrap().unwrap();
    assert_eq!(last.ticket.stream(), third);
    assert_eq!(k.status(other, 2), Some(Status::Skipped));
    k.job_done(last.ticket, true, 5).unwrap();
    assert!(k.next_job(5).unwrap().is_none());
    assert_eq!(k.status(s, 1), Some(Status::Success));
    assert_eq!(k.status(third, 1), Some(Status::Success));
}
