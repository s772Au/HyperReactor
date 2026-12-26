//! Scheduling priority and bounded anti-starvation on top of the resource
//! reservations. A round's arbitration rank comes from its own TriggerConfig
//! snapshot (`schedule.priority`, larger = earlier); legacy `set_priority`
//! keeps its old numeric meaning (smaller = more urgent) for the input stack,
//! for layering and now also for arbitration. Only Waiting calls whose deps
//! already succeeded can be granted or charged fair-turn bypasses.

use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{ExternalSpec, SourceKind},
    },
    input::{Change, Control, Inputs, Value},
    tools::*,
    triggers::Event,
};
use std::sync::Arc;

const NOW: u64 = 1;
const CLICK_A: &str = r#"{"action":{"click":{"x":1,"y":2}}}"#;
const CLICK_B: &str = r#"{"action":{"click":{"x":9,"y":9}}}"#;
const SPEAK: &str = r#"{"action":{"speak":{"text":"hi"}}}"#;
const CLICK_VOICE: &str = r#"{"action":{"click":{"x":1,"y":2}},"extra_resources":["voice"]}"#;
const DEP_CLICK: &str = r#"{"after":[1],"action":{"click":{"x":7,"y":7}}}"#;
const HOLD_W: &str = r#"{"action":{"hold_key":{"code":87}}}"#;
const KEY_UP_W: &str = r#"{"action":{"key_up":{"code":87}}}"#;

/// One legacy slot with a model stream; no configuration, so rank 128.
fn start_legacy(k: &mut Kernel, slot: usize) -> (Handle, Stream) {
    let h = k.register(slot, Rights::ALL).unwrap();
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    (h, s)
}

/// One contract-configured Llm instance fired from an external channel. The
/// round snapshots `schedule.priority` from this real TriggerConfig.
fn start_config(k: &mut Kernel, slot: usize, priority: u8) -> (Handle, Stream) {
    let channel = format!("s{slot}");
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.clone(),
    });
    config.schedule.priority = priority;
    config.limits.expires_at_us = Some(1_000_000_000);
    let h = k
        .register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .expect("the instance is registered");
    let t = k
        .trigger(h, Event::ExternalChannel { channel }, 0, || true)
        .expect("the instance fires");
    let s = k.open_stream(t, 0).unwrap();
    (h, s)
}

fn start_priority(k: &mut Kernel, slot: usize, priority: u8) -> (Handle, Stream) {
    let (h, s) = start_legacy(k, slot);
    k.set_priority(s, priority).unwrap();
    (h, s)
}

fn enqueue(k: &mut Kernel, s: Stream, id: u32, cmd: &str, now: u64) {
    k.tool_chunk(s, id, cmd.as_bytes(), true, now).unwrap();
}

#[test]
fn configured_priority_orders_waiting_grants_but_never_preempts_a_running_holder() {
    let mut k = Kernel::new(8);
    let (_, low) = start_config(&mut k, 0, 1);
    let (_, high) = start_config(&mut k, 1, 5);
    // Low arrives first; both conflicting clicks are waiting when reserve runs.
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    enqueue(&mut k, high, 1, CLICK_B, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("one conflicting call is granted");
    assert_eq!(
        first.ticket.stream(),
        high,
        "the configured higher priority goes first"
    );
    assert_eq!(
        first.priority, 128,
        "Job.priority stays the legacy u8 for the input stack"
    );
    assert!(
        k.next_job(NOW).unwrap().is_none(),
        "the conflicting low call waits"
    );
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k.next_job(NOW).unwrap().expect("the low call is not lost");
    assert_eq!(second.ticket.stream(), low);
    k.job_done(second.ticket, true, NOW).unwrap();

    // A later high-priority call never preempts the low call that already runs.
    let (_, low) = start_config(&mut k, 2, 1);
    let (_, high) = start_config(&mut k, 3, 9);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    let held = k
        .next_job(NOW)
        .unwrap()
        .expect("the low call is granted while alone");
    assert_eq!(held.ticket.stream(), low);
    enqueue(&mut k, high, 1, CLICK_B, NOW);
    assert!(
        k.next_job(NOW).unwrap().is_none(),
        "Running is never preempted"
    );
    assert!(k.valid_job(held.ticket));
    assert_eq!(k.status(low, 1), Some(Status::Running));
    k.job_done(held.ticket, true, NOW).unwrap();
    let later = k
        .next_job(NOW)
        .unwrap()
        .expect("the high call goes next after release");
    assert_eq!(later.ticket.stream(), high);
    k.job_done(later.ticket, true, NOW).unwrap();
}

#[test]
fn priority_also_orders_waiting_calls_that_conflict_only_by_extra_class() {
    let mut k = Kernel::new(4);
    let (_, low) = start_config(&mut k, 0, 1);
    let (_, high) = start_config(&mut k, 1, 5);
    enqueue(&mut k, low, 1, CLICK_VOICE, NOW);
    enqueue(&mut k, high, 1, SPEAK, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("the class-conflicting pair has one grant");
    assert_eq!(
        first.ticket.stream(),
        high,
        "priority ordering covers extra class leases"
    );
    assert!(
        k.next_job(NOW).unwrap().is_none(),
        "the extra voice class blocks low"
    );
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the class lease is released on completion");
    assert_eq!(second.ticket.stream(), low);
    k.job_done(second.ticket, true, NOW).unwrap();
}

#[test]
fn equal_priority_keeps_round_and_call_arrival_order_for_configured_and_legacy_rounds() {
    let mut k = Kernel::new(4);
    let (_, a) = start_config(&mut k, 0, 3);
    let (_, b) = start_config(&mut k, 1, 3);
    enqueue(&mut k, a, 1, CLICK_A, NOW);
    enqueue(&mut k, a, 2, CLICK_B, NOW);
    enqueue(&mut k, b, 1, SPEAK, NOW);
    enqueue(&mut k, b, 2, CLICK_B, NOW);
    let first = k.next_job(NOW).unwrap().expect("A1 is first by arrival");
    assert_eq!((first.ticket.stream(), first.ticket.id()), (a, 1));
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("independent speak runs although it arrived later");
    assert_eq!((second.ticket.stream(), second.ticket.id()), (b, 1));
    assert!(k.next_job(NOW).unwrap().is_none());
    k.job_done(first.ticket, true, NOW).unwrap();
    let third = k
        .next_job(NOW)
        .unwrap()
        .expect("A2 keeps the round/call order over B2");
    assert_eq!((third.ticket.stream(), third.ticket.id()), (a, 2));
    k.job_done(third.ticket, true, NOW).unwrap();
    let fourth = k.next_job(NOW).unwrap().expect("B2 follows");
    assert_eq!((fourth.ticket.stream(), fourth.ticket.id()), (b, 2));
    k.job_done(fourth.ticket, true, NOW).unwrap();
    k.job_done(second.ticket, true, NOW).unwrap();

    // Legacy streams without any priority keep the old default rank (128), so
    // equal-priority conflicting calls still go in arrival order, one at a time.
    let (_, a) = start_legacy(&mut k, 2);
    let (_, b) = start_legacy(&mut k, 3);
    enqueue(&mut k, a, 1, CLICK_A, NOW);
    enqueue(&mut k, b, 1, CLICK_B, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("legacy default still grants the earlier round");
    assert_eq!(first.ticket.stream(), a);
    assert_eq!(first.priority, 128);
    assert!(k.next_job(NOW).unwrap().is_none());
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the earlier requester goes first");
    assert_eq!(second.ticket.stream(), b);
    k.job_done(second.ticket, true, NOW).unwrap();
}

#[test]
fn default_anchor_maps_config_priority_one_to_legacy_128_and_zero_below_it() {
    let mut k = Kernel::new(4);
    let (_, configured_default) = start_config(&mut k, 0, 1);
    let (_, legacy) = start_legacy(&mut k, 1);
    enqueue(&mut k, configured_default, 1, CLICK_A, NOW);
    enqueue(&mut k, legacy, 1, CLICK_B, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("both default-anchor calls are equal rank");
    assert_eq!(
        first.ticket.stream(),
        configured_default,
        "p=1 (rank 128) ties legacy rank 128 by arrival"
    );
    assert_eq!(first.priority, 128);
    assert!(k.next_job(NOW).unwrap().is_none());
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the equal-ranked legacy call follows");
    assert_eq!(second.ticket.stream(), legacy);
    k.job_done(second.ticket, true, NOW).unwrap();

    // schedule.priority=0 is lower than the p=1 default anchor: its rank 129
    // loses to a legacy default (128) even when it arrived first.
    let (_, p0) = start_config(&mut k, 2, 0);
    let (_, legacy) = start_legacy(&mut k, 3);
    enqueue(&mut k, p0, 1, CLICK_A, NOW);
    enqueue(&mut k, legacy, 1, CLICK_B, NOW);
    let first = k.next_job(NOW).unwrap().expect("both calls are waiting");
    assert_eq!(
        first.ticket.stream(),
        legacy,
        "p=0 maps to rank 129, below the legacy default anchor 128"
    );
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k.next_job(NOW).unwrap().expect("the p=0 call follows");
    assert_eq!(second.ticket.stream(), p0);
    k.job_done(second.ticket, true, NOW).unwrap();
}

#[test]
fn a_ready_low_call_is_promoted_after_exactly_four_higher_priority_conflicting_grants() {
    let mut k = Kernel::new(16);
    let (_, low) = start_config(&mut k, 0, 1);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    for i in 0..4 {
        let (_, h) = start_config(&mut k, 1 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("a higher priority conflicting grant passes the low call");
        assert_eq!(
            job.ticket.stream(),
            h,
            "higher priority grant {i} goes first"
        );
        assert!(k.next_job(NOW).unwrap().is_none());
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    // Five: the low call was bypassed four times and is now a fair turn. A
    // fresh higher-priority newcomer must queue behind it.
    let (_, newcomer) = start_config(&mut k, 5, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let turn = k
        .next_job(NOW)
        .unwrap()
        .expect("the promoted call is served next");
    assert_eq!(
        turn.ticket.stream(),
        low,
        "after K=4 bypasses the low call has its fair turn"
    );
    k.job_done(turn.ticket, true, NOW).unwrap();
    let late = k
        .next_job(NOW)
        .unwrap()
        .expect("the new high call still follows without starvation");
    assert_eq!(late.ticket.stream(), newcomer);
    k.job_done(late.ticket, true, NOW).unwrap();
}

#[test]
fn promoted_calls_are_served_in_fair_turn_order_not_static_rank_order() {
    let mut k = Kernel::new(24);
    // L1's click depends on call 1, which stays Running while we work. Its
    // static rank (126, config p=3) is higher than L2's (128, p=1).
    let (_, l1) = start_config(&mut k, 0, 3);
    let (_, l2) = start_config(&mut k, 1, 1);
    enqueue(&mut k, l1, 1, SPEAK, NOW);
    enqueue(&mut k, l1, 2, DEP_CLICK, NOW);
    let parent = k
        .next_job(NOW)
        .unwrap()
        .expect("the dependency parent is grantable");
    assert_eq!((parent.ticket.stream(), parent.ticket.id()), (l1, 1));
    enqueue(&mut k, l2, 1, CLICK_A, NOW);
    // Four higher-priority clicks bypass L2; L1's dependent click is not ready.
    for i in 0..4 {
        let (_, h) = start_config(&mut k, 2 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("a higher priority click passes L2");
        assert_eq!(job.ticket.stream(), h);
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    // L2 is promoted now, but its turn is taken by the host: it must neither
    // dispatch nor collect new bypasses while taken.
    let held_turn = k.take_stream_turn(l2).unwrap();
    // Release L1's dependency. Its click is now ready with a higher static
    // rank than L2; four more high grants promote it, after L2.
    k.job_done(parent.ticket, true, NOW).unwrap();
    for i in 0..4 {
        let (_, h) = start_config(&mut k, 6 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("high clicks still pass L1 before its promotion");
        assert_eq!(
            job.ticket.stream(),
            h,
            "L1 has not been bypassed K times yet ({i})"
        );
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    k.restore_stream_turn(l2, held_turn).unwrap();
    let (_, newcomer) = start_config(&mut k, 10, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("two promoted calls and a newcomer are grantable");
    assert_eq!(
        first.ticket.stream(),
        l2,
        "the earlier promoted call is served first, regardless of static rank"
    );
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the later promoted call keeps its place");
    assert_eq!(
        second.ticket.stream(),
        l1,
        "promoted FIFO goes before a fresh non-promoted high call"
    );
    k.job_done(second.ticket, true, NOW).unwrap();
    let last = k
        .next_job(NOW)
        .unwrap()
        .expect("the newcomer follows the promoted queue");
    assert_eq!(last.ticket.stream(), newcomer);
    k.job_done(last.ticket, true, NOW).unwrap();
    assert_eq!(k.status(l1, 2), Some(Status::Success));
}

#[test]
fn independent_resources_stay_parallel_under_priority() {
    let mut k = Kernel::new(2);
    let (_, low) = start_config(&mut k, 0, 1);
    let (_, high) = start_config(&mut k, 1, 9);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    enqueue(&mut k, high, 1, SPEAK, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("the higher priority call is returned first");
    assert_eq!(first.ticket.stream(), high);
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the independent low click does not wait for speak");
    assert_eq!(second.ticket.stream(), low);
    assert_eq!(k.status(high, 1), Some(Status::Running));
    assert_eq!(k.status(low, 1), Some(Status::Running));
    k.job_done(first.ticket, true, NOW).unwrap();
    k.job_done(second.ticket, true, NOW).unwrap();
}

#[test]
fn unsatisfied_dependencies_are_not_bypassed_and_failed_parents_skip_children() {
    let mut k = Kernel::new(24);
    let (_, low) = start_config(&mut k, 0, 1);
    let (_, voice) = start_config(&mut k, 1, 5);
    enqueue(&mut k, low, 1, SPEAK, NOW);
    enqueue(&mut k, low, 2, DEP_CLICK, NOW);
    enqueue(&mut k, voice, 1, SPEAK, NOW);
    let holder = k
        .next_job(NOW)
        .unwrap()
        .expect("the higher priority speak takes the voice face");
    assert_eq!(holder.ticket.stream(), voice);
    assert!(
        k.next_job(NOW).unwrap().is_none(),
        "low's parent speak waits for voice; its child has an unsatisfied dependency"
    );

    for i in 0..4 {
        let (_, h) = start_config(&mut k, 2 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("high clicks run while the child is dependency-blocked");
        assert_eq!(
            job.ticket.stream(),
            h,
            "dependency-blocked child must not be promoted ({i})"
        );
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    k.job_done(holder.ticket, true, NOW).unwrap();
    let parent = k
        .next_job(NOW)
        .unwrap()
        .expect("low's parent speak runs once voice is free");
    assert_eq!((parent.ticket.stream(), parent.ticket.id()), (low, 1));
    k.job_done(parent.ticket, true, NOW).unwrap();
    // The child is ready now. Four fresh high gates are needed; the four
    // grants while it was dependency-blocked did not count.
    for i in 0..4 {
        let (_, h) = start_config(&mut k, 6 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("a fresh high call still passes the just-ready child");
        assert_eq!(
            job.ticket.stream(),
            h,
            "only ready bypasses count, fresh grant {i}"
        );
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    let (_, newcomer) = start_config(&mut k, 10, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let child = k
        .next_job(NOW)
        .unwrap()
        .expect("after four ready bypasses the child is promoted");
    assert_eq!(child.ticket.stream(), low);
    assert_eq!(child.ticket.id(), 2);
    k.job_done(child.ticket, true, NOW).unwrap();
    let late = k
        .next_job(NOW)
        .unwrap()
        .expect("the fresh high call follows without starvation");
    assert_eq!(late.ticket.stream(), newcomer);
    k.job_done(late.ticket, true, NOW).unwrap();

    // Failed parent: dependent child is Skipped, never dispatched or promoted.
    let (_, broken) = start_config(&mut k, 11, 1);
    enqueue(&mut k, broken, 1, CLICK_A, NOW);
    enqueue(&mut k, broken, 2, DEP_CLICK, NOW);
    let parent = k
        .next_job(NOW)
        .unwrap()
        .expect("the parent click runs alone");
    assert_eq!((parent.ticket.stream(), parent.ticket.id()), (broken, 1));
    k.job_done(parent.ticket, false, NOW).unwrap();
    assert!(k.next_job(NOW).unwrap().is_none());
    assert_eq!(k.status(broken, 2), Some(Status::Skipped));
}

#[test]
fn a_revoked_waiting_high_call_does_not_count_as_a_bypass() {
    let mut k = Kernel::new(16);
    let (_, low) = start_config(&mut k, 0, 1);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    for i in 0..3 {
        let (_, h) = start_config(&mut k, 1 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("three high grants pass the low call");
        assert_eq!(job.ticket.stream(), h);
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    // A revoked waiter is Denied in the same pass that grants the next real high call.
    let (bad, bad_stream) = start_config(&mut k, 4, 9);
    enqueue(&mut k, bad_stream, 1, CLICK_B, NOW);
    assert!(k.revoke(None, bad, Rights::HID, |_, _, _| true));
    let (_, good) = start_config(&mut k, 5, 5);
    enqueue(&mut k, good, 1, CLICK_B, NOW);
    let job = k
        .next_job(NOW)
        .unwrap()
        .expect("the valid high call gets the grant");
    assert_eq!(
        job.ticket.stream(),
        good,
        "the revoked waiter must not promote the low call"
    );
    assert_eq!(
        k.status(bad_stream, 1),
        Some(Status::Denied),
        "revoked waiter is terminal in this pass"
    );
    k.job_done(job.ticket, true, NOW).unwrap();
    // That fourth real grant was the K-th ready bypass: the low call now wins
    // over a fresh high-priority newcomer.
    let (_, newcomer) = start_config(&mut k, 6, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let promoted = k
        .next_job(NOW)
        .unwrap()
        .expect("the low call is promoted after four real grants");
    assert_eq!(promoted.ticket.stream(), low);
    k.job_done(promoted.ticket, true, NOW).unwrap();
    let last = k.next_job(NOW).unwrap().expect("the newcomer follows");
    assert_eq!(last.ticket.stream(), newcomer);
    k.job_done(last.ticket, true, NOW).unwrap();
}

#[test]
fn a_cancelled_waiting_high_call_does_not_count_as_a_bypass() {
    let mut k = Kernel::new(16);
    let (_, low) = start_config(&mut k, 0, 1);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    for i in 0..3 {
        let (_, h) = start_config(&mut k, 1 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("three high grants pass the low call");
        assert_eq!(job.ticket.stream(), h);
        k.job_done(job.ticket, true, NOW).unwrap();
    }
    let (_, cancelled) = start_config(&mut k, 4, 9);
    enqueue(&mut k, cancelled, 1, CLICK_B, NOW);
    k.abort_stream(cancelled, NOW).unwrap();
    assert_eq!(k.status(cancelled, 1), Some(Status::Cancelled));
    let (_, good) = start_config(&mut k, 5, 5);
    enqueue(&mut k, good, 1, CLICK_B, NOW);
    let job = k
        .next_job(NOW)
        .unwrap()
        .expect("the valid high call gets the grant");
    assert_eq!(
        job.ticket.stream(),
        good,
        "the cancelled waiter must not promote the low call"
    );
    k.job_done(job.ticket, true, NOW).unwrap();
    let (_, newcomer) = start_config(&mut k, 6, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let promoted = k
        .next_job(NOW)
        .unwrap()
        .expect("the low call is promoted after four real grants");
    assert_eq!(promoted.ticket.stream(), low);
    k.job_done(promoted.ticket, true, NOW).unwrap();
    let last = k.next_job(NOW).unwrap().expect("the newcomer follows");
    assert_eq!(last.ticket.stream(), newcomer);
    k.job_done(last.ticket, true, NOW).unwrap();
}

#[test]
fn failed_and_revoked_holders_release_but_their_grants_still_count() {
    let mut k = Kernel::new(16);
    let (_, low) = start_config(&mut k, 0, 1);
    enqueue(&mut k, low, 1, CLICK_A, NOW);
    for i in 0..4 {
        let (handle, h) = start_config(&mut k, 1 + i, 5);
        enqueue(&mut k, h, 1, CLICK_B, NOW);
        let job = k
            .next_job(NOW)
            .unwrap()
            .expect("a high call passes the waiting low call");
        assert_eq!(job.ticket.stream(), h);
        if i % 2 == 0 {
            assert!(k.revoke(None, handle, Rights::HID, |_, _, _| true));
            k.job_done(job.ticket, false, NOW).unwrap();
            assert_eq!(
                k.status(h, 1),
                Some(Status::Denied),
                "revoked high holder ended Denied"
            );
        } else {
            k.job_done(job.ticket, false, NOW).unwrap();
            assert_eq!(
                k.status(h, 1),
                Some(Status::Failed),
                "failed high holder ended Failed"
            );
        }
    }
    let (_, newcomer) = start_config(&mut k, 5, 9);
    enqueue(&mut k, newcomer, 1, CLICK_B, NOW);
    let promoted = k
        .next_job(NOW)
        .unwrap()
        .expect("the low call is promoted after failed/revoked grants");
    assert_eq!(
        promoted.ticket.stream(),
        low,
        "failed and revoked grants count as bypasses; their leases were released"
    );
    k.job_done(promoted.ticket, true, NOW).unwrap();
    let last = k.next_job(NOW).unwrap().expect("the newcomer follows");
    assert_eq!(last.ticket.stream(), newcomer);
    k.job_done(last.ticket, true, NOW).unwrap();
}

#[test]
fn set_priority_keeps_legacy_input_stack_and_layering_while_ordering_waiters() {
    let mut k = Kernel::new(3);
    let mut inputs = Inputs::default();
    let (_, low) = start_priority(&mut k, 0, 5);
    let (peer_h, peer) = start_priority(&mut k, 1, 5);
    let (high_h, high) = start_priority(&mut k, 2, 0);
    enqueue(&mut k, low, 1, HOLD_W, NOW);
    let hold = k.next_job(NOW).unwrap().expect("the hold is granted");
    assert_eq!(
        hold.priority, 5,
        "Job.priority keeps the legacy numeric meaning"
    );
    enqueue(&mut k, peer, 1, KEY_UP_W, NOW);
    assert!(
        k.next_job(NOW).unwrap().is_none(),
        "equal legacy priority does not stack"
    );
    assert_eq!(
        inputs.begin(&k, &hold, Value::Down(false)).unwrap(),
        Some(Change(Control::Key(87), Value::Down(true)))
    );
    enqueue(&mut k, high, 1, KEY_UP_W, NOW);
    let up = k
        .next_job(NOW)
        .unwrap()
        .expect("a more urgent legacy layer may stack over the hold");
    assert_eq!(up.priority, 0);
    assert_eq!(up.source, high_h);
    assert!(
        !k.valid_job(hold.ticket),
        "the lower legacy layer is invalidated, as before"
    );
    assert_eq!(
        inputs.begin(&k, &up, Value::Down(true)).unwrap(),
        Some(Change(Control::Key(87), Value::Down(false)))
    );
    k.job_done(up.ticket, true, NOW).unwrap();
    k.job_done(hold.ticket, true, NOW).unwrap();
    let peer_up = k
        .next_job(NOW)
        .unwrap()
        .expect("the equal-priority release runs after both");
    assert_eq!((peer_up.source, peer_up.priority), (peer_h, 5));
    k.job_done(peer_up.ticket, true, NOW).unwrap();

    // set_priority also feeds the arbitration rank: lower legacy number =
    // more urgent, so it wins a conflict against an earlier lower-priority waiter.
    let mut k = Kernel::new(2);
    let (_, slow) = start_priority(&mut k, 0, 20);
    let (_, urgent) = start_priority(&mut k, 1, 1);
    enqueue(&mut k, slow, 1, CLICK_A, NOW);
    enqueue(&mut k, urgent, 1, CLICK_B, NOW);
    let first = k
        .next_job(NOW)
        .unwrap()
        .expect("both conflicting calls are waiting");
    assert_eq!(
        first.ticket.stream(),
        urgent,
        "set_priority(1) is more urgent than set_priority(20)"
    );
    assert_eq!(first.priority, 1);
    assert!(k.next_job(NOW).unwrap().is_none());
    k.job_done(first.ticket, true, NOW).unwrap();
    let second = k
        .next_job(NOW)
        .unwrap()
        .expect("the lower legacy priority call is still queued");
    assert_eq!(second.ticket.stream(), slow);
    assert_eq!(second.priority, 20);
    k.job_done(second.ticket, true, NOW).unwrap();
}
