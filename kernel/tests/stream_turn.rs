//! Taking the turn of an open stream out of the kernel and giving it back.
//! While the host holds it, intents that need a turn (management, reply,
//! signal, call, program) can run at once; the round keeps running, new
//! submissions and every closing step wait for the turn to come back.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Outcome, Rights, Ring, Turn,
    admission::Limits,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, SourceKind},
    },
    entries::Builtin,
    harness::{Harness, schema},
    inference::Protocol,
    prompt::{CachePoint, Offer},
    timing::Window,
    tools::{Action, Error, Freshness, Job, Status, Stream},
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::json;
use std::sync::Arc;

fn model() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    }
}
/// A legacy model slot with an open stream.
fn stream(k: &mut Kernel, slot: usize, rights: Rights) -> (Handle, Stream) {
    let h = k.register_trigger(slot, rights, model()).unwrap();
    let t = k.trigger(h, Event::External, 1, || true).unwrap();
    let s = k.open_stream(t, 1).unwrap();
    (h, s)
}
/// A bare slot with an open stream: `dispatch` starts a round whatever is in
/// flight, so a second turn of one source is easy to get.
fn bare_stream(k: &mut Kernel, slot: usize) -> (Handle, Stream) {
    let h = k.register(slot, Rights::ALL).unwrap();
    let turn = k.dispatch(h).unwrap();
    let s = k.open_stream(turn, 0).unwrap();
    (h, s)
}
fn issue(k: &mut Kernel, s: Stream, id: u32, cmd: &str, now: u64) -> Job {
    k.tool_chunk(s, id, cmd.as_bytes(), true, now).unwrap();
    k.next_job(now).unwrap().unwrap()
}
fn collect(k: &mut Kernel, s: Stream) -> Turn {
    k.collect_stream(s, &mut Window::new(1))
        .unwrap()
        .expect("a successful stream returns its turn")
}
const CLICK: &str = r#"{"action":{"click":{"x":1,"y":2}}}"#;
const SPEAK: &str = r#"{"action":{"speak":{"text":"hi"}}}"#;
/// The turn a refused give-back hands back: it has to be the one that went in.
fn refused(result: Result<(), (Turn, Error)>, source: Handle) -> Turn {
    match result {
        Ok(()) => panic!("a wrong turn was accepted"),
        Err((turn, Error::Mismatch)) => {
            assert_eq!(turn.source(), source);
            turn
        }
        Err((_, other)) => panic!("unexpected {other:?}"),
    }
}
fn kernel() -> Kernel {
    Kernel::with_limits(
        6,
        Limits {
            base_rpm: 600,
            hard_rpm: 600,
            voice_rpm: 0,
            concurrency: 8,
            voice_slots: 0,
        },
    )
    .expect("valid limits")
}
fn point(tag: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role": "system", "content": tag})],
        vec![schema()],
        Protocol::Functions,
    )
    .expect("a committed prefix")
}
/// A contract model instance on its own channel, with a bound prompt.
fn contract(k: &mut Kernel, slot: usize, ring: Ring, channel: &str) -> Handle {
    k.define_tool("click", Offer::Direct(Builtin::Click));
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: channel.to_string(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Tools,
            params: json!({"names": ["click"]}).as_object().cloned().expect("an object"),
            ..Default::default()
        },
    ];
    let h = k
        .register_config(slot, ring, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(h, point(channel)));
    h
}

#[test]
fn a_renewal_on_the_stream_survives_the_give_back() {
    let mut k = Kernel::new(2);
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    let mut harness = Harness::new(k);
    // The host takes the turn out of the open stream and renews with it.
    let mut turn = harness.kernel_mut().take_stream_turn(s).unwrap();
    assert_eq!(turn.source(), h);
    assert_eq!(harness.tg(&mut turn, "+", 2), Ok(json!(true)));
    harness.kernel_mut().restore_stream_turn(s, turn).unwrap();
    // The stream closes and is collected as usual, with the renewal in it:
    // the instance goes on instead of entering its Grace round.
    harness.kernel_mut().close_stream(s, 3).unwrap();
    let turn = collect(harness.kernel_mut(), s);
    assert_eq!(harness.finish(turn), Outcome::Continued);
    assert!(
        harness
            .kernel_mut()
            .trigger(h, Event::External, 4, || true)
            .is_some()
    );
}

#[test]
fn new_submissions_wait_for_the_turn_to_come_back() {
    let mut k = Kernel::new(1);
    let (_, s) = stream(&mut k, 0, Rights::ALL);
    // One call is queued before the turn is taken.
    k.tool_chunk(s, 1, CLICK.as_bytes(), true, 2).unwrap();
    let turn = k.take_stream_turn(s).unwrap();
    assert_eq!(
        k.tool_chunk(s, 2, CLICK.as_bytes(), true, 2),
        Err(Error::TurnTaken)
    );
    // No new dispatch from this round either, and no way to end it.
    assert!(matches!(k.next_job(2), Err(Error::TurnTaken)));
    assert_eq!(k.close_stream(s, 2), Err(Error::TurnTaken));
    assert_eq!(k.abort_stream(s, 2), Err(Error::TurnTaken));
    assert!(matches!(
        k.collect_stream(s, &mut Window::new(1)),
        Err(Error::TurnTaken)
    ));
    // A second take is refused: one turn, one holder.
    assert!(matches!(k.take_stream_turn(s), Err(Error::TurnTaken)));
    k.restore_stream_turn(s, turn).unwrap();
    // The queued call is dispatched, the one submitted in between follows it.
    let job = k.next_job(3).unwrap().expect("the queued call runs");
    assert_eq!(job.ticket.id(), 1);
    assert_eq!(k.status(s, 1), Some(Status::Running));
    assert_eq!(k.status(s, 2), None, "a refused chunk leaves nothing queued");
}

#[test]
fn a_wrong_turn_is_refused_and_returned_unchanged() {
    let mut k = Kernel::new(2);
    let (a, sa) = bare_stream(&mut k, 0);
    let (b, sb) = bare_stream(&mut k, 1);
    let taken = k.take_stream_turn(sa).unwrap();
    // The turn of another round is not the one that was taken.
    let other = k.take_stream_turn(sb).unwrap();
    assert_eq!(other.source(), b);
    let other = refused(k.restore_stream_turn(sa, other), b);
    k.restore_stream_turn(sb, other).unwrap();
    // A turn of the right source but another sequence is refused too.
    let later = k.dispatch(a).unwrap();
    let later = refused(k.restore_stream_turn(sa, later), a);
    k.fail(later);
    // The right turn is accepted; a second give-back is not.
    k.restore_stream_turn(sa, taken).unwrap();
    let spare = k.dispatch(b).unwrap();
    let spare = refused(k.restore_stream_turn(sa, spare), b);
    k.fail(spare);
    k.close_stream(sa, 1).unwrap();
    k.close_stream(sb, 1).unwrap();
    let turn = collect(&mut k, sa);
    k.fail(turn);
    let turn = collect(&mut k, sb);
    k.fail(turn);
}

#[test]
fn taking_and_giving_back_repeats() {
    let mut k = Kernel::new(1);
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    for round in 0..3u64 {
        let now = 2 + round * 2;
        let turn = k.take_stream_turn(s).unwrap();
        assert_eq!(turn.source(), h);
        assert_eq!(
            k.tool_chunk(s, 1, CLICK.as_bytes(), true, now),
            Err(Error::TurnTaken)
        );
        k.restore_stream_turn(s, turn).unwrap();
    }
    let job = issue(&mut k, s, 1, CLICK, 20);
    assert_eq!(k.status(s, 1), Some(Status::Running));
    k.job_done(job.ticket, true, 21).unwrap();
    k.close_stream(s, 22).unwrap();
    let turn = collect(&mut k, s);
    assert_eq!(turn.source(), h);
    k.fail(turn);
}

#[test]
fn jobs_already_dispatched_keep_running_while_the_turn_is_taken() {
    let mut k = Kernel::new(2);
    let (_, s) = stream(&mut k, 0, Rights::ALL);
    let (_, other) = stream(&mut k, 1, Rights::ALL);
    let first = issue(&mut k, s, 1, CLICK, 2);
    k.tool_chunk(s, 2, CLICK.as_bytes(), true, 2).unwrap();
    k.tool_chunk(other, 1, SPEAK.as_bytes(), true, 2).unwrap();
    // The round is taken with one job running and one waiting.
    let turn = k.take_stream_turn(s).unwrap();
    assert!(k.valid_job(first.ticket));
    assert!(k.valid_job_at(first.ticket, 3));
    // The waiting call of the taken round is withheld; other rounds go on.
    let theirs = k.next_job(3).unwrap().expect("the other round is served");
    assert_eq!(theirs.ticket.stream(), other);
    assert_eq!(k.status(s, 2), Some(Status::Waiting));
    // The job in flight is acknowledged as usual.
    k.job_done(first.ticket, true, 4).unwrap();
    assert_eq!(k.status(s, 1), Some(Status::Success));
    assert!(matches!(k.next_job(5), Err(Error::TurnTaken)));
    k.job_done(theirs.ticket, true, 5).unwrap();
    // Back in the kernel, the withheld call is dispatched.
    k.restore_stream_turn(s, turn).unwrap();
    let second = k.next_job(6).unwrap().expect("the waiting call runs");
    assert_eq!(second.ticket.stream(), s);
    k.job_done(second.ticket, true, 7).unwrap();
    k.close_stream(s, 8).unwrap();
    let turn = collect(&mut k, s);
    k.fail(turn);
    k.close_stream(other, 9).unwrap();
    let turn = collect(&mut k, other);
    k.fail(turn);
}

#[test]
fn management_on_the_stream_governs_the_effects_that_follow() {
    let mut k = kernel();
    let t2 = k.register_trigger(0, Rights::ALL, model()).unwrap();
    let t4 = contract(&mut k, 3, Ring::System, "four");
    let mut h = Harness::new(k);
    h.allow(t4, t4, "stop").unwrap();
    let open = |h: &mut Harness, who: Handle, event: Event, now: u64| {
        let turn = h.kernel_mut().trigger(who, event, now, || true).unwrap();
        h.kernel_mut().open_stream(turn, now).unwrap()
    };
    // While T2's stream is open and its turn is out, the host takes the HID
    // of this round's instance away.
    let s = open(&mut h, t2, Event::External, 1);
    assert!(h.kernel().permits(t2, Rights::HID));
    let turn = h.kernel_mut().take_stream_turn(s).unwrap();
    assert!(h.kernel_mut().revoke(None, t2, Rights::HID, |_, _, _| true));
    h.kernel_mut().restore_stream_turn(s, turn).unwrap();
    // A click that arrives later in the same stream is refused at dispatch.
    h.kernel_mut()
        .tool_chunk(s, 1, CLICK.as_bytes(), true, 2)
        .unwrap();
    assert!(h.kernel_mut().next_job(2).unwrap().is_none());
    assert_eq!(h.kernel_mut().status(s, 1), Some(Status::Denied));
    h.kernel_mut().close_stream(s, 3).unwrap();
    let turn = collect(h.kernel_mut(), s);
    h.kernel_mut().fail(turn);

    // The same through tg on the taken turn: `stop all` revokes everything
    // the round holds, and the click that follows in that stream is refused.
    let s = open(
        &mut h,
        t4,
        Event::ExternalChannel {
            channel: "four".into(),
        },
        4,
    );
    let mut turn = h.kernel_mut().take_stream_turn(s).unwrap();
    assert_eq!(h.tg(&mut turn, "stop T4 all", 5), Ok(json!(true)));
    assert!(!h.kernel().permits(t4, Rights::HID));
    h.kernel_mut().restore_stream_turn(s, turn).unwrap();
    h.kernel_mut()
        .tool_chunk(s, 1, CLICK.as_bytes(), true, 6)
        .unwrap();
    assert!(h.kernel_mut().next_job(6).unwrap().is_none());
    assert_eq!(h.kernel_mut().status(s, 1), Some(Status::Denied));
    h.kernel_mut().close_stream(s, 7).unwrap();
    let turn = collect(h.kernel_mut(), s);
    h.kernel_mut().fail(turn);
}
#[test]
fn a_local_signal_stream_is_never_taken() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let s = k.local_signal(h, Action::Capture, 1).unwrap();
    assert!(matches!(k.take_stream_turn(s), Err(Error::Invalid)));
    let job = k.next_job(1).unwrap().expect("the local call is dispatched");
    k.job_done(job.ticket, true, 2).unwrap();
    assert_eq!(k.collect_local(s), Ok(Status::Success));
}

#[test]
fn a_taken_turn_is_consumed_by_nothing_but_the_give_back() {
    let mut k = Kernel::new(1);
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    let turn = k.take_stream_turn(s).unwrap();
    // A second round of the same turn would be unreachable: refused, and the
    // turn comes back.
    let turn = match k.open_stream(turn, 2) {
        Err(back) => {
            assert_eq!(back.source(), h);
            back
        }
        Ok(_) => panic!("a second round was opened for a taken turn"),
    };
    // The checked entries hand the turn back; the plain ones do nothing at all.
    let turn = match k.try_fail(turn) {
        Err(back) => back,
        Ok(()) => panic!("a taken turn was consumed by try_fail"),
    };
    let turn = match k.try_finish(turn, Decision::Silent) {
        Err(back) => back,
        Ok(_) => panic!("a taken turn was consumed by try_finish"),
    };
    k.fail(turn.twin());
    assert_eq!(k.finish(turn.twin(), Decision::Silent), Outcome::Stale);
    // Nothing was released: the round is still in flight, so the host may not
    // rebind its policy, and the stream still answers that its turn is out.
    let policy = Freshness {
        max_age_us: None,
        skip_after_newer_success: true,
    };
    assert!(!k.configure_freshness(h, policy));
    assert_eq!(k.close_stream(s, 3), Err(Error::TurnTaken));
    // Given back, the round ends as usual and the instance is free again.
    k.restore_stream_turn(s, turn).unwrap();
    k.close_stream(s, 4).unwrap();
    let turn = collect(&mut k, s);
    k.fail(turn);
    assert!(k.configure_freshness(h, policy));
    assert!(k.trigger(h, Event::External, 5, || true).is_some());
}

#[test]
fn a_twin_can_be_given_back_when_the_turn_is_lost() {
    let mut k = Kernel::new(1);
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    let turn = k.take_stream_turn(s).unwrap();
    let spare = turn.twin();
    assert_eq!(spare.source(), h);
    drop(turn);
    // The round is still taken, and the twin is a handle to the same round:
    // it is accepted in place of the lost turn.
    assert_eq!(k.close_stream(s, 2), Err(Error::TurnTaken));
    k.restore_stream_turn(s, spare).unwrap();
    k.close_stream(s, 3).unwrap();
    let turn = collect(&mut k, s);
    assert_eq!(turn.source(), h);
    k.fail(turn);
}

#[test]
fn a_turn_given_back_commits_its_branch() {
    let mut k = kernel();
    let t2 = contract(&mut k, 1, Ring::System, "two");
    let mut h = Harness::new(k);
    let turn = h
        .kernel_mut()
        .trigger(
            t2,
            Event::ExternalChannel {
                channel: "two".into(),
            },
            1,
            || true,
        )
        .unwrap();
    let s = h.kernel_mut().open_stream(turn, 1).unwrap();
    let mut turn = h.kernel_mut().take_stream_turn(s).unwrap();
    // While the turn is out, its branch is not committed: the turn has not
    // been collected.
    assert!(
        h.kernel_mut()
            .commit_branch(&mut turn, vec![json!({"role": "assistant", "content": "x"})])
            .is_none()
    );
    h.kernel_mut().restore_stream_turn(s, turn).unwrap();
    h.kernel_mut().close_stream(s, 2).unwrap();
    let mut turn = collect(h.kernel_mut(), s);
    let point = h
        .kernel_mut()
        .commit_branch(
            &mut turn,
            vec![json!({"role": "assistant", "content": "committed"})],
        )
        .expect("the branch commits once the turn is back and collected");
    // The prefix the round was emitted with, plus the committed delta.
    assert_eq!(point.items().count(), 2);
    h.kernel_mut().fail(turn);
}

#[test]
fn a_second_handle_to_one_round_opens_no_second_round() {
    let mut k = Kernel::new(1);
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    let turn = k.take_stream_turn(s).unwrap();
    let twin = turn.twin();
    // Neither handle opens a second round of the same sequence.
    let turn = match k.open_stream(turn, 2) {
        Err(back) => back,
        Ok(_) => panic!("a second round was opened for a taken turn"),
    };
    match k.open_stream(twin, 2) {
        Err(back) => assert_eq!(back.source(), h),
        Ok(_) => panic!("a twin opened a second round of the same sequence"),
    }
    k.restore_stream_turn(s, turn).unwrap();
    k.close_stream(s, 3).unwrap();
    let turn = collect(&mut k, s);
    let twin = turn.twin();
    // The round is completed once. A second completion of it, through the
    // other handle, releases nothing a second time.
    k.fail(turn);
    k.fail(twin);
    let policy = Freshness {
        max_age_us: None,
        skip_after_newer_success: true,
    };
    assert!(k.configure_freshness(h, policy));
    assert!(k.trigger(h, Event::External, 4, || true).is_some());
}

#[test]
fn completing_one_round_twice_releases_nothing_twice() {
    let mut k = Kernel::with_limits(
        2,
        Limits {
            base_rpm: 600,
            hard_rpm: 600,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        },
    )
    .expect("valid limits");
    let (h, s) = stream(&mut k, 0, Rights::ALL);
    let turn = k.take_stream_turn(s).unwrap();
    let twin = turn.twin();
    k.restore_stream_turn(s, turn).unwrap();
    k.close_stream(s, 2).unwrap();
    let turn = collect(&mut k, s);
    k.fail(turn);
    assert_eq!(k.admission_charges(), (1, 0));
    // The second completion of the same round: no panic, no second release.
    k.fail(twin);
    assert_eq!(k.admission_charges(), (1, 0));
    // The instance is free: the next round is admitted.
    let next = k
        .trigger(h, Event::External, 3, || true)
        .expect("the next round starts");
    assert_eq!(k.admission_charges(), (2, 0));
    k.fail(next);
}