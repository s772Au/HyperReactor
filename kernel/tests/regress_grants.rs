//! Retiring or replacing a caller generation must fence the named calls it already
//! issued. A delivered child turn holds a clone of the grant token, so the token
//! has to be cancelled, not merely dropped.
use hyperreactor_kernel::{
    Decision::{Renew, Silent},
    Handle, Kernel, Outcome, Rights, Turn,
    entries::*,
    programs::*,
    tools::*,
    triggers::*,
};
use serde_json::json;

fn rights() -> Rights {
    Rights::FIRE | Rights::RUN | Rights::RENEW
}
fn cfg(target: Target, source: Source) -> Trigger {
    Trigger {
        target,
        source,
        policy: None,
        expires_us: 100,
        max_fires: 20.try_into().unwrap(),
    }
}
/// One LLM caller slot holding a named-call grant on one program entry. The callee
/// outlives the caller, so only the caller's retirement can fence the calls.
fn setup() -> (Kernel, Handle, Handle, Target) {
    let mut k = Kernel::new(4);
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
    let caller = k
        .register_trigger(
            0,
            rights() | Rights::SIGNAL,
            cfg(Target::Llm, Source::External),
        )
        .unwrap();
    let callee = k
        .register_trigger(
            1,
            rights() | Rights::VIEW,
            Trigger {
                expires_us: 1_000,
                ..cfg(read, Source::Signal)
            },
        )
        .unwrap();
    assert!(k.set_call_grant(caller, read, true));
    (k, caller, callee, read)
}
fn queue(k: &mut Kernel, t: Turn, event: u64) {
    k.enqueue_program(Invocation { turn: t, event }).unwrap();
}
/// Two delivered calls: the first is dequeued and running, the second stays queued.
fn deliver(k: &mut Kernel, caller: Handle, callee: Handle) -> (Turn, Invocation) {
    let turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    let (running, _) = k
        .call(&turn, callee, json!(1), 1, |_, _| true, || panic!())
        .unwrap();
    let (queued, _) = k
        .call(&turn, callee, json!(2), 1, |_, _| true, || panic!())
        .unwrap();
    queue(k, running, 1);
    queue(k, queued, 2);
    let active = k.next_program(17, 2, |_| panic!()).unwrap();
    (turn, active)
}

#[test]
fn expiry_retirement_fences_queued_and_inflight_named_calls() {
    let (mut k, caller, callee, _) = setup();
    let (turn, mut active) = deliver(&mut k, caller, callee);
    assert_eq!(active.event, 1);
    // The caller trigger expires: no program cancellation, so the slot retires.
    k.expire(100);
    let mut recycled = Vec::new();
    assert!(k.next_program(17, 3, |e| recycled.push(e)).is_none());
    assert_eq!(recycled, [2]);
    assert!(!k.reply(&mut active.turn, json!(0)));
    assert!(k.program_effect(&active.turn, Action::Capture, 3).is_err());
    k.fail(active.turn);
    assert_eq!(k.finish(turn, Renew), Outcome::Stopped);
}

#[test]
fn fire_revocation_fences_delivered_calls_and_regrant_does_not_revive_them() {
    let (mut k, caller, callee, read) = setup();
    let (turn, mut active) = deliver(&mut k, caller, callee);
    assert!(k.revoke(None, caller, Rights::FIRE, |_, _, _| true));
    // A fresh grant on the draining generation must not revive the old calls.
    assert!(k.set_call_grant(caller, read, true));
    let mut recycled = Vec::new();
    assert!(k.next_program(17, 3, |e| recycled.push(e)).is_none());
    assert_eq!(recycled, [2]);
    assert!(!k.reply(&mut active.turn, json!(0)));
    assert!(k.program_effect(&active.turn, Action::Capture, 3).is_err());
    k.fail(active.turn);
    assert_eq!(k.finish(turn, Renew), Outcome::Stopped);
}

#[test]
fn generation_change_fences_calls_of_the_retired_generation() {
    let (mut k, caller, callee, _) = setup();
    let turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    let (child, _) = k
        .call(&turn, callee, json!(1), 1, |_, _| true, || panic!())
        .unwrap();
    queue(&mut k, child, 1);
    // The caller is done, its call is still queued. The slot retires to vacant.
    assert_eq!(k.finish(turn, Renew), Outcome::Continued);
    assert!(k.revoke(None, caller, Rights::FIRE, |_, _, _| true));
    assert!(k.register(0, Rights::ALL).is_some());
    let mut recycled = Vec::new();
    assert!(k.next_program(17, 2, |e| recycled.push(e)).is_none());
    assert_eq!(recycled, [1]);
}

#[test]
fn silent_stop_fences_calls_issued_before_the_grace_turn() {
    let (mut k, caller, callee, _) = setup();
    let turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    let (child, _) = k
        .call(&turn, callee, json!(1), 1, |_, _| true, || panic!())
        .unwrap();
    queue(&mut k, child, 1);
    assert_eq!(k.finish(turn, Silent), Outcome::ScheduleGrace);
    let grace = k.trigger(caller, Event::Grace, 2, || true).unwrap();
    assert_eq!(k.finish(grace, Silent), Outcome::Stopped);
    let mut recycled = Vec::new();
    assert!(k.next_program(17, 3, |e| recycled.push(e)).is_none());
    assert_eq!(recycled, [1]);
}
