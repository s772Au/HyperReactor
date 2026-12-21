//! W9/W7: a device-applied effect keeps its applied receipt when the
//! source that delegated it later ends or its grant is withdrawn. Revocation
//! fences not-yet-dispatched effects and later requests; it cannot turn an
//! already-applied device effect into Denied.

use hyperreactor_kernel::{
    Decision, Handle, Kernel, Outcome, Rights,
    entries::{Builtin, KERNEL_ID}, programs::Invocation, timing::Window, tools::*, triggers::*,
};
use std::num::NonZeroU32;

fn trigger(target: Target, source: Source, max_fires: u32) -> Trigger {
    Trigger {
        target,
        source,
        policy: None,
        expires_us: u64::MAX / 2,
        max_fires: NonZeroU32::new(max_fires).unwrap(),
    }
}

fn setup() -> (Kernel, Handle, Handle) {
    let mut k = Kernel::new(4);
    k.set_receipt_limit(64);
    let cap = Target::Kernel(Builtin::Capture);
    let caller = k
        .register_trigger(0, Rights::ALL, trigger(Target::Llm, Source::External, 1))
        .unwrap();
    let callee = k
        .register_trigger(1, Rights::ALL, trigger(cap, Source::Signal, 4))
        .unwrap();
    assert!(k.set_call_grant(caller, cap, true));
    (k, caller, callee)
}

/// T2 calls a Kernel Program capture through its named grant. T2's one
/// allowed round ends naturally *before* the capture's applied receipt
/// arrives. The capture was already dispatched while T2 was valid; its
/// terminal state must be Success, not Denied.
#[test]
fn applied_capture_after_source_exhausts_remains_success() {
    let (mut k, caller, callee) = setup();
    let turn = k.trigger(caller, Event::External, 0, || true).unwrap();
    let child = k
        .signal(&turn, callee, 1, |_, _| true, || panic!())
        .unwrap();
    let child_source = child.source();
    k.enqueue_program(Invocation { turn: child, event: 1 }).unwrap();
    let run = k.next_program(KERNEL_ID, 2, |_| panic!()).unwrap();
    let stream = k.invoke_kernel(run.turn, 2).unwrap();
    let job = k.next_job(2).unwrap().expect("capture dispatched");
    // The caller's only allowed round is done. This is what the host does
    // when its LLM round commits: finish(Stopped/Exhausted) retires the slot.
    let outcome = k.finish(turn, Decision::Renew);
    assert!(matches!(outcome, Outcome::Stopped), "caller exhausted: {outcome:?}");
    // The child turn was consumed by invoke_kernel; its already-dispatched
    // ticket must still settle truthfully after the source ended.
    // The already-dispatched capture is applied by the device.
    k.job_done(job.ticket, true, 3).unwrap();
    assert_eq!(
        k.status(stream, 1),
        Some(Status::Success),
        "an applied receipt must not be requalified as Denied"
    );
    let receipts: Vec<_> = k.receipts(child_source, 0, u64::MAX).collect();
    let capture = receipts.iter().find(|r| r.method == Builtin::Capture).expect("capture receipt");
    assert!(capture.reported_success);
    assert_eq!(capture.status, Status::Success);
    let (collected, outcome) = k.collect_result(stream, Decision::Renew, serde_json::Value::Null).unwrap();
    assert_eq!(collected, Status::Success, "outcome {outcome:?}");
}

/// Explicit withdrawal of the caller's grant/enum after the effect was
/// dispatched: later requests are refused, but the applied receipt stays
/// truthful (Success) and is never replayed.
#[test]
fn explicit_grant_revocation_does_not_deny_an_already_applied_capture() {
    let (mut k, caller, callee) = setup();
    let turn = k.trigger(caller, Event::External, 0, || true).unwrap();
    let child = k
        .signal(&turn, callee, 1, |_, _| true, || panic!())
        .unwrap();
    k.enqueue_program(Invocation { turn: child, event: 1 }).unwrap();
    let run = k.next_program(KERNEL_ID, 2, |_| panic!()).unwrap();
    let stream = k.invoke_kernel(run.turn, 2).unwrap();
    let job = k.next_job(2).unwrap().expect("capture dispatched");
    assert!(k.set_call_grant(caller, Target::Kernel(Builtin::Capture), false));
    assert!(!k.valid_job(job.ticket), "a withdrawn grant fences new dispatch");

    k.job_done(job.ticket, true, 3).unwrap();
    assert_eq!(
        k.status(stream, 1),
        Some(Status::Success),
        "the applied receipt is not requalified as Denied by a withdrawn grant"
    );
    let (collected, _outcome) = k.collect_result(stream, Decision::Renew, serde_json::Value::Null).unwrap();
    assert_eq!(collected, Status::Success);
    k.fail(turn);
}

/// A stream abort (broken provider stream / estop path) cancels queued calls
/// and consumes the turn, but a click that was already dispatched and then
/// applied by the device keeps its applied receipt. It is never replayed.
#[test]
fn applied_action_after_stream_abort_keeps_success_and_is_not_replayed() {
    let mut k = Kernel::new(2);
    k.set_receipt_limit(64);
    let h = k.register(0, Rights::ALL).unwrap();
    let turn = k.dispatch(h).unwrap();
    let stream = k.open_stream(turn, 0).unwrap();
    k.tool_chunk(stream, 1, br#"{"action":{"click":{"x":1,"y":2}}}"#, true, 1)
        .unwrap();
    let job = k.next_job(1).unwrap().expect("click dispatched");
    k.abort_stream(stream, 2).unwrap();
    assert!(!k.valid_job(job.ticket), "the abort fences new dispatch");
    k.job_done(job.ticket, true, 3).unwrap();
    assert_eq!(k.status(stream, 1), Some(Status::Success));
    let receipts: Vec<_> = k.receipts(job.source, 0, u64::MAX).collect();
    assert!(
        receipts.iter().any(|receipt| receipt.reported_success && receipt.status == Status::Success),
        "the receipt reports the applied click: {receipts:?}"
    );
    assert!(k.next_job(3).unwrap().is_none(), "nothing is replayed");
    let mut window = Window::new(1);
    assert!(k.collect_stream(stream, &mut window).unwrap().is_none());
}

/// Expiry of the caller retires its slot and cancels the grant token its
/// signal child held. A capture dispatched before expiry and applied after
/// it still settles Success; a later slot reuse does not rewrite that receipt.
#[test]
fn applied_capture_after_caller_expiry_and_slot_reuse_keeps_success() {
    let mut k = Kernel::new(4);
    k.set_receipt_limit(64);
    let cap = Target::Kernel(Builtin::Capture);
    let caller = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                policy: None,
                expires_us: 100,
                max_fires: NonZeroU32::new(4).unwrap(),
            },
        )
        .unwrap();
    let callee = k
        .register_trigger(1, Rights::ALL, trigger(cap, Source::Signal, 4))
        .unwrap();
    assert!(k.set_call_grant(caller, cap, true));
    let turn = k.trigger(caller, Event::External, 0, || true).unwrap();
    let child = k
        .signal(&turn, callee, 1, |_, _| true, || panic!())
        .unwrap();
    let child_source = child.source();
    k.enqueue_program(Invocation { turn: child, event: 1 }).unwrap();
    let run = k.next_program(KERNEL_ID, 2, |_| panic!()).unwrap();
    let stream = k.invoke_kernel(run.turn, 2).unwrap();
    let job = k.next_job(2).unwrap().expect("capture dispatched");
    k.expire(100);
    assert!(!k.valid_job(job.ticket), "expiry fences the undelivered result");
    k.job_done(job.ticket, true, 101).unwrap();
    assert_eq!(k.status(stream, 1), Some(Status::Success));
    assert!(k.finish(turn, Decision::Renew) != Outcome::Continued, "the expired caller does not continue");
    // Reusing the retired caller slot is a new generation; it cannot revive
    // old calls nor rewrite the already-applied capture's receipt.
    let _new_generation = k.register(0, Rights::ALL);
    let receipts: Vec<_> = k.receipts(child_source, 0, u64::MAX).collect();
    assert!(
        receipts.iter().any(|receipt| receipt.reported_success && receipt.status == Status::Success),
        "the applied receipt survives expiry and slot reuse: {receipts:?}"
    );
    let (collected, _outcome) = k.collect_result(stream, Decision::Renew, serde_json::Value::Null).unwrap();
    assert_eq!(collected, Status::Success);
}
