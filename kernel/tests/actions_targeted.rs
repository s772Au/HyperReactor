//! The two targeted forms the device bridge needs: `fill_at` and `scroll_at`.
//! They carry a coordinate, need the rights of `type` and `scroll`, claim what
//! those claim, and are Kernel Program entries under their own names.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    entries::{Builtin, KERNEL_ID},
    input::{Inputs, Refused, Value},
    programs,
    tools::{Action, Error, Job, Status, Stream},
    triggers::{Event, Source, Target, Trigger},
};

/// One legacy slot with a model stream.
fn stream(k: &mut Kernel, slot: usize, rights: Rights, priority: u8) -> (Handle, Stream) {
    let h = k.register(slot, rights).unwrap();
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.set_priority(s, priority).unwrap();
    (h, s)
}
fn enqueue(k: &mut Kernel, s: Stream, id: u32, cmd: &str, now: u64) {
    k.tool_chunk(s, id, cmd.as_bytes(), true, now).unwrap();
}
fn issue(k: &mut Kernel, s: Stream, id: u32, cmd: &str, now: u64) -> Job {
    enqueue(k, s, id, cmd, now);
    k.next_job(now).unwrap().unwrap()
}

const FILL_AT: &str = r#"{"action":{"fill_at":{"x":1,"y":2,"text":"hi"}}}"#;
const SCROLL_AT: &str = r#"{"action":{"scroll_at":{"x":1,"y":2,"dx":0,"dy":120}}}"#;

#[test]
fn targeted_forms_keep_their_json_shape_and_refuse_unknown_fields() {
    let mut k = Kernel::new(1);
    let (_, s) = stream(&mut k, 0, Rights::ALL, 1);
    let mut now = 1;
    let fill = issue(&mut k, s, 1, FILL_AT, now);
    assert_eq!(
        format!("{:?}", fill.action),
        "FillAt { x: 1, y: 2, text: \"hi\" }"
    );
    assert_eq!(fill.action.builtin(), Builtin::FillAt);
    assert_eq!(Builtin::FillAt.name(), "fill_at");
    now += 1;
    k.job_done(fill.ticket, true, now).unwrap();
    now += 1;
    let scroll = issue(&mut k, s, 2, SCROLL_AT, now);
    assert_eq!(
        format!("{:?}", scroll.action),
        "ScrollAt { x: 1, y: 2, dx: 0, dy: 120 }"
    );
    assert_eq!(scroll.action.builtin(), Builtin::ScrollAt);
    assert_eq!(Builtin::ScrollAt.name(), "scroll_at");
    now += 1;
    k.job_done(scroll.ticket, true, now).unwrap();
    now += 1;
    // Both are distinct entries, and distinct from `type` and `scroll`.
    assert_ne!(Builtin::FillAt, Builtin::Type);
    assert_ne!(Builtin::ScrollAt, Builtin::Scroll);
    assert_eq!(Builtin::FillAt.rights(), Builtin::Type.rights());
    assert_eq!(Builtin::ScrollAt.rights(), Builtin::Scroll.rights());
    for bad in [
        r#"{"action":{"fill_at":{"x":1,"y":2,"text":"hi","clear":true}}}"#,
        r#"{"action":{"fill_at":{"x":1,"y":2}}}"#,
        r#"{"action":{"fill_at":{"x":1,"text":"hi"}}}"#,
        r#"{"action":{"fill_at":{"x":1,"y":2,"text":7}}}"#,
        r#"{"action":{"fill_at":{"object":1,"text":"hi"}}}"#,
        r#"{"action":{"scroll_at":{"x":1,"y":2,"dx":0,"dy":120,"z":0}}}"#,
        r#"{"action":{"scroll_at":{"x":1,"y":2}}}"#,
        r#"{"action":{"scroll_at":{"x":1,"y":2,"dy":120}}}"#,
        r#"{"action":{"scroll_at":{"dx":0,"dy":120}}}"#,
        r#"{"action":{"scroll_at":{"x":"1","y":2,"dx":0,"dy":120}}}"#,
        r#"{"action":{"fill":{"x":1,"y":2,"text":"hi"}}}"#,
    ] {
        assert_eq!(
            k.tool_chunk(s, 50, bad.as_bytes(), true, now),
            Err(Error::Invalid),
            "{bad}"
        );
    }
}

#[test]
fn targeted_forms_need_the_rights_of_type_and_scroll() {
    let mut k = Kernel::new(2);
    let (_, poor) = stream(&mut k, 0, Rights::FIRE, 1);
    let (_, rich) = stream(&mut k, 1, Rights::FIRE | Rights::HID, 1);
    let mut now = 1;
    for (id, cmd) in [(1, FILL_AT), (2, SCROLL_AT)] {
        enqueue(&mut k, poor, id, cmd, now);
        assert!(k.next_job(now).unwrap().is_none(), "{cmd}");
        assert_eq!(k.status(poor, id), Some(Status::Denied), "{cmd}");
        now += 1;
        let job = issue(&mut k, rich, id, cmd, now);
        assert_eq!(job.action.builtin().rights(), Rights::HID);
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        now += 1;
    }
}

#[test]
fn targeted_forms_claim_what_type_and_scroll_claim() {
    let mut k = Kernel::new(3);
    let (a, sa) = stream(&mut k, 0, Rights::ALL, 1);
    let (b, sb) = stream(&mut k, 1, Rights::ALL, 1);
    let mut now = 1;
    // `fill_at` types: nothing else that types or presses a key runs beside it.
    for (id, other) in [
        (1, r#"{"action":{"type":{"text":"hi"}}}"#),
        (2, r#"{"action":{"fill_object":{"object":7,"text":"hi"}}}"#),
        (3, r#"{"action":{"press":{"code":65}}}"#),
    ] {
        now += 1;
        let first = issue(&mut k, sa, id, FILL_AT, now);
        now += 1;
        enqueue(&mut k, sb, id, other, now);
        assert!(k.next_job(now).unwrap().is_none(), "{other}");
        now += 1;
        k.job_done(first.ticket, true, now).unwrap();
        now += 1;
        let second = k.next_job(now).unwrap().unwrap();
        assert_eq!(second.source, b, "{other}");
        now += 1;
        k.job_done(second.ticket, true, now).unwrap();
    }
    // `scroll_at` holds the pointer: nothing else that moves it runs beside it.
    for (id, other) in [
        (11, r#"{"action":{"scroll":{"dx":0,"dy":120}}}"#),
        (12, r#"{"action":{"scroll_object":{"object":7,"dx":0,"dy":120}}}"#),
        (13, r#"{"action":{"move":{"x":1,"y":2}}}"#),
        (14, r#"{"action":{"hover":{"x":1,"y":2}}}"#),
    ] {
        now += 1;
        let first = issue(&mut k, sa, id, SCROLL_AT, now);
        now += 1;
        enqueue(&mut k, sb, id, other, now);
        assert!(k.next_job(now).unwrap().is_none(), "{other}");
        now += 1;
        k.job_done(first.ticket, true, now).unwrap();
        now += 1;
        let second = k.next_job(now).unwrap().unwrap();
        assert_eq!(second.source, b, "{other}");
        now += 1;
        k.job_done(second.ticket, true, now).unwrap();
    }
    // What never touches the pointer or the keyboard is not held back.
    now += 1;
    let typing = issue(&mut k, sa, 21, FILL_AT, now);
    now += 1;
    let speak = issue(&mut k, sb, 21, r#"{"action":{"speak":{"text":"hi"}}}"#, now);
    assert_eq!(speak.source, b);
    now += 1;
    k.job_done(typing.ticket, true, now).unwrap();
    k.job_done(speak.ticket, true, now).unwrap();
    assert_eq!(a.slot(), 0);
}

#[test]
fn a_wheel_at_a_coordinate_leaves_the_pointer_where_it_is() {
    let mut k = Kernel::new(1);
    let mut state = Inputs::default();
    let (_, s) = stream(&mut k, 0, Rights::ALL, 1);
    let scroll = issue(&mut k, s, 1, SCROLL_AT, 1);
    assert_eq!(
        state.begin(&k, &scroll, Value::Position(4, 5)),
        Ok(None),
        "the wheel event does not move the pointer"
    );
    k.job_done(scroll.ticket, true, 2).unwrap();
    let fill = issue(&mut k, s, 2, FILL_AT, 3);
    assert_eq!(
        state.begin(&k, &fill, Value::Position(4, 5)),
        Err(Refused::Invalid),
        "typing holds no control"
    );
    k.job_done(fill.ticket, true, 4).unwrap();
}

#[test]
fn targeted_forms_are_kernel_program_entries() {
    let mut k = Kernel::new(4);
    let caller = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let caller_turn = k.trigger(caller, Event::External, 1, || true).unwrap();
    let mut now = 2;
    for (slot, (name, args, builtin)) in [
        (
            "fill_at",
            r#"{"x":1,"y":2,"text":"hi"}"#,
            Builtin::FillAt,
        ),
        (
            "scroll_at",
            r#"{"x":1,"y":2,"dx":0,"dy":120}"#,
            Builtin::ScrollAt,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(Target::Kernel(method)) = k.resolve(KERNEL_ID, name) else {
            panic!("{name} is not a Kernel Program entry");
        };
        assert_eq!(method, builtin);
        let h = k
            .register_trigger(
                1 + slot,
                Rights::ALL,
                Trigger {
                    target: Target::Kernel(method),
                    source: Source::Signal,
                    expires_us: u64::MAX,
                    max_fires: 100.try_into().unwrap(),
                    policy: None,
                },
            )
            .unwrap();
        assert!(k.set_call_grant(caller, Target::Kernel(method), true));
        let (child, _reply) = k
            .call(
                &caller_turn,
                h,
                serde_json::from_str::<serde_json::Value>(args).unwrap(),
                now,
                |_, _| true,
                || panic!(),
            )
            .unwrap();
        k.enqueue_program(programs::Invocation { turn: child, event: 0 })
            .unwrap();
        let run = k.next_program(KERNEL_ID, now, |_| panic!()).unwrap();
        let s = k.invoke_kernel(run.turn, now).unwrap();
        let job = k.next_job(now).unwrap().unwrap();
        assert_eq!(job.action.builtin(), method, "{name}");
        assert!(matches!(
            job.action,
            Action::FillAt { x: 1, y: 2, .. } | Action::ScrollAt { x: 1, y: 2, .. }
        ));
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        k.collect_result(s, Decision::Renew, serde_json::json!("ok"))
            .unwrap();
        now += 1;
        assert!(k.set_call_grant(caller, Target::Kernel(method), false));
        assert!(k.signal(&caller_turn, h, now, |_, _| true, || panic!()).is_none());
    }
    k.fail(caller_turn);
}
