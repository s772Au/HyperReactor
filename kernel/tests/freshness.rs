use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights, Ring, Turn, inference::Protocol, input::*, prompt::*,
    timing::Window, tools::*, triggers::*,
};
use serde_json::json;
const CLICK: &[u8] = br#"{"action":{"click":{"x":1,"y":2}}}"#;
const MOVE: &[u8] = br#"{"action":{"move":{"x":8,"y":8,"restore":true}}}"#;
fn setup(age: Option<u64>, skip: bool, target: Target) -> (Kernel, Handle) {
    let mut k = Kernel::new(1);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target,
                source: Source::Periodic {
                    first_us: 0,
                    period_us: 100000.try_into().unwrap(),
                },
                policy: None,
                max_fires: 100.try_into().unwrap(),
                expires_us: 10_000_000,
            },
        )
        .unwrap();
    assert!(k.configure_freshness(
        h,
        Freshness {
            max_age_us: age.map(|v| v.try_into().unwrap()),
            skip_after_newer_success: skip
        }
    ));
    (k, h)
}
fn fire(k: &mut Kernel, h: Handle, n: u64) -> Turn {
    k.trigger(h, Event::Timer, n * 100000, || true).unwrap()
}
fn start(k: &mut Kernel, h: Handle, n: u64) -> Stream {
    let t = fire(k, h, n);
    k.open_stream(t, n * 100000).unwrap()
}
#[test]
fn ten_hz_with_three_hundred_ms_latency_keeps_moving() {
    let (mut k, h) = setup(Some(450000), true, Target::Llm);
    let mut streams = vec![];
    let mut stats = Window::new(10);
    for n in 0..10 {
        streams.push(start(&mut k, h, n));
        if n >= 3 {
            let s = streams[n as usize - 3];
            let now = n * 100000;
            k.tool_chunk(s, 1, CLICK, true, now).unwrap();
            let j = k.next_job(now).unwrap().unwrap();
            assert_eq!(j.ticket.stream(), s);
            k.job_done(j.ticket, true, now).unwrap();
            k.close_stream(s, now).unwrap();
            let t = k.collect_stream(s, &mut stats).unwrap().unwrap();
            k.finish(t, Decision::Renew);
        }
    }
    assert_eq!(stats.snapshot().ttfa.unwrap().samples, 7);
}

#[test]
fn completion_survives_collection_and_only_conflicting_effects_are_dropped() {
    let (mut k, h) = setup(None, true, Target::Llm);
    let old = start(&mut k, h, 0);
    let new = start(&mut k, h, 1);
    k.tool_chunk(new, 1, CLICK, true, 200000).unwrap();
    let j = k.next_job(200000).unwrap().unwrap();
    k.job_done(j.ticket, true, 210000).unwrap();
    k.close_stream(new, 210000).unwrap();
    let t = k.collect_stream(new, &mut Window::new(1)).unwrap().unwrap();
    k.finish(t, Decision::Renew);
    k.tool_chunk(old, 1, MOVE, true, 300000).unwrap();
    k.tool_chunk(
        old,
        2,
        br#"{"after":[1],"action":{"speak":{"text":"moved"}}}"#,
        true,
        300000,
    )
    .unwrap();
    k.tool_chunk(
        old,
        3,
        br#"{"action":{"speak":{"text":"other"}}}"#,
        true,
        300000,
    )
    .unwrap();
    let next = k.next_job(300000).unwrap().unwrap();
    assert_eq!(next.ticket.id(), 3);
    assert_eq!(k.status(old, 1), Some(Status::Stale));
    assert_eq!(k.status(old, 2), Some(Status::Skipped));
}

#[test]
fn failed_newer_attempt_and_keep_all_do_not_block_older_jobs() {
    for (skip, success) in [(true, false), (false, true)] {
        let (mut k, h) = setup(None, skip, Target::Llm);
        let a = start(&mut k, h, 0);
        let b = start(&mut k, h, 1);
        k.tool_chunk(b, 1, CLICK, true, 110000).unwrap();
        let ticket = k.next_job(110000).unwrap().unwrap().ticket;
        k.tool_chunk(a, 1, CLICK, true, 120000).unwrap();
        assert!(k.next_job(120000).unwrap().is_none());
        k.job_done(ticket, success, 130000).unwrap();
        assert_eq!(k.next_job(130000).unwrap().unwrap().ticket.stream(), a);
    }
}
#[test]
fn deadline_counts_from_trigger_and_not_response_or_device_completion() {
    let (mut k, h) = setup(Some(350000), false, Target::Llm);
    let t = fire(&mut k, h, 0);
    let s = k.open_stream(t, 100000).unwrap();
    for id in 1..=2 {
        k.tool_chunk(s, id, CLICK, true, 300000).unwrap();
    }
    let j = k.next_job(300000).unwrap().unwrap();
    assert!(k.valid_job_at(j.ticket, 349999));
    assert!(!k.valid_job_at(j.ticket, 350000));
    k.job_done(j.ticket, true, 360000).unwrap();
    assert_eq!(k.status(s, 1), Some(Status::Success));
    assert!(k.next_job(360000).unwrap().is_none());
    assert_eq!(k.status(s, 2), Some(Status::Stale));
}
#[test]
fn program_effect_carries_the_original_firing_sequence() {
    let (mut k, h) = setup(None, true, Target::Program(7));
    let old = fire(&mut k, h, 0);
    let new = fire(&mut k, h, 1);
    k.program_effect(&new, Action::Click { x: 0, y: 1 }, 200000)
        .unwrap();
    let j = k.next_job(200000).unwrap().unwrap();
    k.job_done(j.ticket, true, 210000).unwrap();
    let s = k
        .program_effect(&old, Action::Click { x: 3, y: 4 }, 220000)
        .unwrap();
    assert!(k.next_job(220000).unwrap().is_none());
    assert_eq!(k.status(s, 1), Some(Status::Stale));
}
#[test]
fn a_newer_success_does_not_restore_a_superseded_layer() {
    let (mut k, h) = setup(None, true, Target::Llm);
    let mut device = Inputs::default();
    let old = start(&mut k, h, 0);
    k.tool_chunk(old, 1, MOVE, true, 1).unwrap();
    let a = k.next_job(1).unwrap().unwrap();
    device.begin_at(&k, &a, Value::Position(0, 0), 2).unwrap();
    let new = start(&mut k, h, 1);
    k.set_priority(new, 1).unwrap();
    k.tool_chunk(
        new,
        1,
        br#"{"action":{"move":{"x":9,"y":9,"restore":true}}}"#,
        true,
        110000,
    )
    .unwrap();
    let b = k.next_job(110000).unwrap().unwrap();
    device
        .begin_at(&k, &b, Value::Position(8, 8), 110000)
        .unwrap();
    assert_eq!(
        device.reconcile(&k, Some(b.ticket), |_| Value::Position(9, 9)),
        [Change(Control::Pointer, Value::Position(0, 0))]
    );
    k.job_done(b.ticket, true, 120000).unwrap();
    assert!(!k.valid_job(a.ticket));
}
#[test]
fn tool_index_is_optional_and_ring_defaults_are_not_a_permission() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let history = vec![
        json!({"type":"tool_search_output","tools":[{"name":"foo"}]}),
        json!({"type":"function_call","name":"foo"}),
        json!({"type":"function_call_output","output":"ok"}),
    ];
    let cp = CachePoint::committed(
        history.clone(),
        vec![json!({"type":"tool_search","execution":"client"})],
        Protocol::Functions,
    )
    .unwrap();
    assert!(k.bind_search_prompt(h, cp.clone(), vec![]));
    let t = k.dispatch(h).unwrap();
    assert_eq!(t.ring(), Ring::Reactor);
    assert!(k.can_search_tools(&t));
    assert_eq!(
        cp.tool_mentions()[1].site,
        ToolSite::Loaded { item: 0, tool: 0 }
    );
    assert_eq!(cp.tool_mentions()[2].site, ToolSite::Called(1));
    assert_eq!(
        k.responses_request(&t, 0, Window::new(1).snapshot(), |_| panic!())
            .unwrap()["input"],
        json!(history)
    );
}
