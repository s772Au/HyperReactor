//! The caller a woken round can read. `call` and `signal` record the sender in
//! the kernel when they deliver; the payload can name whoever it likes.
use hyperreactor_kernel::{
    Kernel, Rights,
    tools::Status,
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::json;

fn model(source: Source) -> Trigger {
    Trigger {
        target: Target::Llm,
        source,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    }
}

#[test]
fn a_called_round_reads_the_real_sender() {
    let mut k = Kernel::new(4);
    let caller = k
        .register_trigger(0, Rights::ALL, model(Source::External))
        .unwrap();
    let callee = k
        .register_trigger(1, Rights::ALL, model(Source::Signal))
        .unwrap();
    let caller_turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    assert_eq!(caller_turn.caller(), None, "a round nobody woke has no caller");
    // The payload names a caller of its own. The kernel does not read it.
    let args = json!({"caller": "T9", "from": "T9", "source": "T9", "text": "hi"});
    let (child, _reply) = k
        .call(&caller_turn, callee, args.clone(), 2, |_, _| true, || true)
        .unwrap();
    assert_eq!(child.caller(), Some(caller));
    assert_eq!(child.sender(), Some(caller));
    assert_eq!(child.source(), callee);
    assert_eq!(child.arguments(), Some(&args), "the payload is passed on as it is");
    // A grandchild reads its own sender, not the first one.
    let third = k
        .register_trigger(2, Rights::ALL, model(Source::Signal))
        .unwrap();
    let (grandchild, _reply) = k
        .call(&child, third, json!({}), 3, |_, _| true, || true)
        .unwrap();
    assert_eq!(grandchild.caller(), Some(callee));
    k.fail(grandchild);
    k.fail(child);
    k.fail(caller_turn);
}

#[test]
fn a_signalled_round_reads_the_real_sender_too() {
    let mut k = Kernel::new(2);
    let caller = k
        .register_trigger(0, Rights::ALL, model(Source::External))
        .unwrap();
    let callee = k
        .register_trigger(1, Rights::ALL, model(Source::Signal))
        .unwrap();
    let caller_turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    let child = k
        .signal(&caller_turn, callee, 2, |_, _| true, || true)
        .unwrap();
    // A signal carries no arguments and no reply channel, only the caller.
    assert_eq!(child.caller(), Some(caller));
    assert_eq!(child.sender(), None);
    assert_eq!(child.arguments(), None);
    assert_eq!(child.source(), callee);
    k.fail(child);
    k.fail(caller_turn);
}

#[test]
fn a_caller_lends_no_right_to_the_callee() {
    let mut k = Kernel::new(4);
    let caller = k
        .register_trigger(0, Rights::ALL, model(Source::External))
        .unwrap();
    // The caller holds HID; the callee does not.
    let weak = k
        .register_trigger(1, Rights::FIRE | Rights::RUN, model(Source::Signal))
        .unwrap();
    let caller_turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    assert!(k.permits(caller, Rights::HID));
    assert!(!k.permits(weak, Rights::HID));
    // The call is delivered and the round reads the real sender. The click it
    // then produces is dispatched under the rights of the callee itself.
    let (child, _reply) = k
        .call(&caller_turn, weak, json!({}), 2, |_, _| true, || true)
        .expect("the call is delivered");
    assert_eq!(child.caller(), Some(caller));
    assert!(!k.permits(child.source(), Rights::HID), "no right came with the caller");
    let stream = k.open_stream(child, 2).unwrap();
    k.tool_chunk(
        stream,
        1,
        r#"{"action":{"click":{"x":1,"y":2}}}"#.as_bytes(),
        true,
        2,
    )
    .unwrap();
    assert!(k.next_job(2).unwrap().is_none());
    assert_eq!(k.status(stream, 1), Some(Status::Denied));
    k.close_stream(stream, 3).unwrap();
    let turn = k
        .collect_stream(stream, &mut hyperreactor_kernel::timing::Window::new(1))
        .unwrap()
        .expect("the turn comes back");
    k.fail(turn);
    // With its own HID the callee is woken, reads the caller, and clicks.
    let strong = k
        .register_trigger(2, Rights::ALL, model(Source::Signal))
        .unwrap();
    let (child, _reply) = k
        .call(&caller_turn, strong, json!({}), 4, |_, _| true, || true)
        .unwrap();
    assert_eq!(child.caller(), Some(caller));
    assert_eq!(child.source(), strong);
    let stream = k.open_stream(child, 4).unwrap();
    k.tool_chunk(
        stream,
        1,
        r#"{"action":{"click":{"x":1,"y":2}}}"#.as_bytes(),
        true,
        4,
    )
    .unwrap();
    let job = k.next_job(4).unwrap().expect("the click is dispatched");
    assert_eq!(job.source, strong);
    k.job_done(job.ticket, true, 5).unwrap();
    k.close_stream(stream, 6).unwrap();
    let turn = k
        .collect_stream(stream, &mut hyperreactor_kernel::timing::Window::new(1))
        .unwrap()
        .expect("the turn comes back");
    k.fail(turn);
    k.fail(caller_turn);
}
#[test]
fn a_round_nobody_woke_has_no_caller() {
    let mut k = Kernel::new(2);
    let periodic = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::Periodic {
                    first_us: 0,
                    period_us: 1_000_000.try_into().unwrap(),
                },
                expires_us: u64::MAX,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let timer = k.trigger(periodic, Event::Timer, 1, || true).unwrap();
    assert_eq!(timer.caller(), None);
    k.fail(timer);
    let external = k
        .register_trigger(1, Rights::ALL, model(Source::External))
        .unwrap();
    let channel = k
        .trigger(external, Event::External, 2, || true)
        .unwrap();
    assert_eq!(channel.caller(), None);
    k.fail(channel);
}
