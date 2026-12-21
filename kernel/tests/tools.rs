use hyperreactor_kernel::{Decision, Kernel, Rights, timing::*, tools::*};
use std::{sync::mpsc, thread, time::Duration};
const CLICK: &[u8] = br#"{"action":{"click":{"x":1,"y":2}}}"#;
const VOICE: &[u8] = br#"{"action":{"speak":{"text":"hello"}}}"#;

fn start(k: &mut Kernel, slot: usize) -> Stream {
    let h = k.register(slot, Rights::ALL).unwrap();
    let turn = k.dispatch(h).unwrap();
    k.open_stream(turn, 0).unwrap()
}

#[test]
fn two_workers_start_before_either_completes_and_before_stream_closes() {
    let mut k = Kernel::new(1);
    let s = start(&mut k, 0);
    k.first_token(s, 120000).unwrap();
    k.tool_chunk(s, 1, &CLICK[..6], false, 130000).unwrap();
    k.tool_chunk(s, 2, VOICE, false, 140000).unwrap();
    assert!(k.next_job(140000).unwrap().is_none());
    k.tool_chunk(s, 1, &CLICK[6..], true, 155000).unwrap();
    let first = k.next_job(155000).unwrap().unwrap();
    assert!(matches!(first.action, Action::Click { .. }));
    let (tx, rx) = mpsc::channel();
    let worker = |job: Job| {
        let sender = tx.clone();
        let (go, wait) = mpsc::channel();
        let task = thread::spawn(move || {
            sender.send(job.ticket).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        (go, task)
    };
    let a = worker(first);
    k.tool_chunk(s, 2, b"", true, 180000).unwrap();
    let second = k.next_job(180000).unwrap().unwrap();
    assert!(matches!(second.action, Action::Speak { .. }));
    let b = worker(second);
    let t1 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let t2 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_ne!(t1, t2);
    assert!(k.valid_job(t1) && k.valid_job(t2));
    assert_eq!(k.first_action_us(s), Some(155000));
    for (go, task) in [b, a] {
        go.send(()).unwrap();
        task.join().unwrap();
    }
    k.job_done(t2, true, 200000).unwrap();
    k.job_done(t1, true, 250000).unwrap();
    k.close_stream(s, 350000).unwrap();
    let mut w = Window::new(8);
    let t = k.collect_stream(s, &mut w).unwrap().unwrap();
    k.finish(t, Decision::Renew);
    let timing = w.snapshot();
    assert_eq!(timing.ttfa.unwrap().p50_us, 155000);
    assert_eq!(timing.response.unwrap().p50_us, 350000);
    let p = Schedule::Periodic {
        next_us: 100000,
        interval_us: 100000.try_into().unwrap(),
    };
    assert_eq!(
        p.forecast(0, 900000, 10, timing).before_action,
        Some((1, 1))
    );
}

#[test]
fn conflict_bypass_fan_in_and_stale_completion() {
    let mut k = Kernel::new(2);
    let s = start(&mut k, 0);
    let other = start(&mut k, 1);
    k.tool_chunk(s, 1, CLICK, true, 1).unwrap();
    k.tool_chunk(s, 2, VOICE, true, 1).unwrap();
    k.tool_chunk(s, 3, br#"{"after":[1,2],"action":"capture"}"#, true, 1)
        .unwrap();
    k.tool_chunk(other, 1, CLICK, true, 1).unwrap();
    k.tool_chunk(
        other,
        2,
        br#"{"action":{"display":{"text":"ok"}}}"#,
        true,
        1,
    )
    .unwrap();
    let a = k.next_job(1).unwrap().unwrap().ticket;
    let b = k.next_job(1).unwrap().unwrap().ticket;
    let c = k.next_job(1).unwrap().unwrap().ticket;
    assert_eq!((c.stream(), c.id()), (other, 2));
    assert!(k.next_job(1).unwrap().is_none());
    k.job_done(a, true, 2).unwrap();
    let d = k.next_job(2).unwrap().unwrap().ticket;
    assert_eq!((d.stream(), d.id()), (other, 1));
    assert_eq!(k.job_done(a, true, 2), Err(Error::Duplicate));
    assert!(k.valid_job(d));
    assert_eq!(k.status(s, 3), Some(Status::Waiting));
    k.job_done(b, true, 3).unwrap();
    assert_eq!(k.next_job(3).unwrap().unwrap().ticket.id(), 3);
}

#[test]
fn failed_prerequisite_skips_dependents_but_independent_action_runs() {
    let mut k = Kernel::new(1);
    let s = start(&mut k, 0);
    k.tool_chunk(s, 1, CLICK, true, 1).unwrap();
    k.tool_chunk(s, 2, br#"{"after":[1],"action":"capture"}"#, true, 1)
        .unwrap();
    k.tool_chunk(
        s,
        3,
        br#"{"after":[2],"action":{"speak":{"text":"ok"}}}"#,
        true,
        1,
    )
    .unwrap();
    k.tool_chunk(s, 4, VOICE, true, 1).unwrap();
    let a = k.next_job(1).unwrap().unwrap();
    k.job_done(a.ticket, false, 2).unwrap();
    assert_eq!(k.next_job(2).unwrap().unwrap().ticket.id(), 4);
    assert_eq!(k.status(s, 2), Some(Status::Skipped));
    assert_eq!(k.status(s, 3), Some(Status::Skipped));
}

#[test]
fn revoked_queued_action_has_no_ttfa_and_revoked_running_action_is_fenced() {
    let mut k = Kernel::new(2);
    let s = start(&mut k, 0);
    let h = k.register(1, Rights::ALL).unwrap();
    let t = k.dispatch(h).unwrap();
    let other = k.open_stream(t, 0).unwrap();
    for stream in [s, other] {
        k.tool_chunk(stream, 1, CLICK, true, 1).unwrap();
    }
    let a = k.next_job(1).unwrap().unwrap();
    assert!(k.revoke(None, h, Rights::HID, |_, _, _| true));
    assert!(k.revoke(None, a.source, Rights::HID, |_, _, _| true));
    assert!(!k.valid_job(a.ticket));
    k.job_done(a.ticket, true, 2).unwrap();
    assert!(k.next_job(2).unwrap().is_none());
    assert_eq!(k.status(other, 1), Some(Status::Denied));
    assert_eq!(k.first_action_us(other), None);
    // The first click was already dispatched; its applied receipt stays
    // truthful even though HID was revoked before the acknowledgement.
    // Only the queued, never-dispatched click on `other` is Denied.
    assert_eq!(k.status(s, 1), Some(Status::Success));
}

#[test]
fn validation_abort_and_resource_cleanup() {
    let mut k = Kernel::new(1);
    let s = start(&mut k, 0);
    assert_eq!(
        k.tool_chunk(s, 1, br#"{"after":[2],"action":"capture"}"#, true, 1),
        Err(Error::Dependency)
    );
    assert_eq!(
        k.tool_chunk(s, 1, br#"{"action":"capture","rights":0}"#, true, 1),
        Err(Error::Invalid)
    );
    k.tool_chunk(s, 1, CLICK, true, 2).unwrap();
    assert_eq!(k.tool_chunk(s, 1, VOICE, true, 2), Err(Error::Duplicate));
    let job = k.next_job(2).unwrap().unwrap();
    k.tool_chunk(s, 2, b"{", false, 3).unwrap();
    assert_eq!(k.close_stream(s, 4), Err(Error::Incomplete));
    k.abort_stream(s, 4).unwrap();
    assert!(!k.valid_job(job.ticket));
    let mut w = Window::new(1);
    assert_eq!(k.collect_stream(s, &mut w).unwrap_err(), Error::Busy);
    k.job_done(job.ticket, false, 5).unwrap();
    assert!(k.collect_stream(s, &mut w).unwrap().is_none());
    assert!(w.snapshot().response.is_none());
}

#[test]
fn multi_resource_is_atomic_and_first_action_may_follow_stream_end() {
    let mut k = Kernel::new(2);
    let s = start(&mut k, 0);
    let b = start(&mut k, 1);
    k.tool_chunk(s, 1, VOICE, true, 1).unwrap();
    k.tool_chunk(b, 1, br#"{"action":{"announce":{"text":"both"}}}"#, true, 1)
        .unwrap();
    let speaker = k.next_job(1).unwrap().unwrap();
    assert!(k.next_job(1).unwrap().is_none());
    k.close_stream(b, 2).unwrap();
    k.tool_chunk(s, 2, br#"{"action":{"display":{"text":"free"}}}"#, true, 3)
        .unwrap();
    let hud = k.next_job(3).unwrap().unwrap();
    k.job_done(speaker.ticket, true, 4).unwrap();
    assert!(k.next_job(4).unwrap().is_none());
    k.job_done(hud.ticket, true, 5).unwrap();
    let both = k.next_job(5).unwrap().unwrap();
    k.job_done(both.ticket, true, 6).unwrap();
    let mut w = Window::new(1);
    let t = k.collect_stream(b, &mut w).unwrap().unwrap();
    k.finish(t, Decision::Renew);
    assert_eq!(w.snapshot().ttfa.unwrap().p50_us, 5);
    assert_eq!(w.snapshot().response.unwrap().p50_us, 2);
}
