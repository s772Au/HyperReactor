use hyperreactor_kernel::{Kernel, Rights, input::*, tools::*};
fn stream(k: &mut Kernel, i: usize, p: u8) -> Stream {
    let h = k.register(i, Rights::ALL).unwrap();
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.set_priority(s, p).unwrap();
    s
}
fn issue(k: &mut Kernel, s: Stream, cmd: &str) -> Job {
    k.tool_chunk(s, 1, cmd.as_bytes(), true, 1).unwrap();
    k.next_job(1).unwrap().unwrap()
}
const W: &str = r#"{"action":{"hold_key":{"code":87}}}"#;
const MOVE: &str = r#"{"action":{"move":{"x":1,"y":2,"restore":true}}}"#;

#[test]
fn independent_keys_buttons_pointer_voice_and_window_channels() {
    let mut k = Kernel::new(1);
    let s = stream(&mut k, 0, 1);
    let calls = [
        W,
        r#"{"action":{"hold_key":{"code":82}}}"#,
        MOVE,
        r#"{"action":{"speak":{"text":"hi"}}}"#,
        r#"{"action":{"hold_button":{"button":"right"}}}"#,
        r#"{"action":{"hold_button":{"button":"left"}}}"#,
        r#"{"action":{"virtual_click":{"window":1,"x":3,"y":4}}}"#,
        r#"{"action":{"virtual_click":{"window":2,"x":3,"y":4}}}"#,
        W,
        r#"{"action":{"focus":{"window":7}}}"#,
        r#"{"action":{"virtual_click":{"window":1,"x":3,"y":4}}}"#,
    ];
    for (id, c) in calls.iter().enumerate() {
        k.tool_chunk(s, id as u32, c.as_bytes(), true, 1).unwrap();
    }
    let mut jobs = vec![];
    while let Some(j) = k.next_job(1).unwrap() {
        jobs.push(j);
    }
    assert_eq!(jobs.len(), 8);
    assert_eq!(k.status(s, 9), Some(Status::Waiting));
    k.job_done(jobs[0].ticket, true, 2).unwrap();
    assert_eq!(k.next_job(2).unwrap().unwrap().ticket.id(), 8);
}

#[test]
fn takeover_releases_once_and_never_revives_revoked_owner() {
    let mut k = Kernel::new(2);
    let mut state = Inputs::default();
    let a = stream(&mut k, 0, 20);
    let b = stream(&mut k, 1, 1);
    let low = issue(&mut k, a, W);
    assert_eq!(
        state.begin(&k, &low, Value::Down(false)).unwrap(),
        Some(Change(Control::Key(87), Value::Down(true)))
    );
    let high = issue(&mut k, b, W);
    assert!(!k.valid_job(low.ticket));
    assert_eq!(state.begin(&k, &high, Value::Down(true)).unwrap(), None);
    k.revoke(None, low.source, Rights::HID, |_, _, _| true);
    assert!(state.reconcile(&k, None, |_| Value::Down(true)).is_empty());
    assert_eq!(
        state.reconcile(&k, Some(high.ticket), |_| Value::Down(true)),
        vec![Change(Control::Key(87), Value::Down(false))]
    );
    k.job_done(high.ticket, true, 2).unwrap();
    assert!(!k.valid_job(low.ticket));
    assert!(
        state
            .reconcile(&k, Some(low.ticket), |_| Value::Down(false))
            .is_empty()
    );
}

#[test]
fn pointer_resumes_valid_parent_and_preserves_user_motion() {
    let mut k = Kernel::new(2);
    let mut state = Inputs::default();
    let a = stream(&mut k, 0, 20);
    let b = stream(&mut k, 1, 1);
    let low = issue(&mut k, a, MOVE);
    state.begin(&k, &low, Value::Position(0, 0)).unwrap();
    let high = issue(
        &mut k,
        b,
        r#"{"action":{"move":{"x":3,"y":4,"restore":true}}}"#,
    );
    state.begin(&k, &high, Value::Position(1, 2)).unwrap();
    assert_eq!(
        state.reconcile(&k, Some(high.ticket), |_| Value::Position(3, 4)),
        vec![Change(Control::Pointer, Value::Position(1, 2))]
    );
    k.job_done(high.ticket, true, 2).unwrap();
    assert!(k.valid_job(low.ticket));
    assert!(
        state
            .reconcile(&k, Some(low.ticket), |_| Value::Position(9, 9))
            .is_empty()
    );
}
#[test]
fn focus_restore_is_opt_in_and_button_baseline_preserved() {
    for (cmd, initial, current, expected) in [
        (
            r#"{"action":{"focus":{"window":2}}}"#,
            Value::Window(1),
            Value::Window(2),
            vec![],
        ),
        (
            r#"{"action":{"focus":{"window":2,"restore":true}}}"#,
            Value::Window(1),
            Value::Window(2),
            vec![Change(Control::Focus, Value::Window(1))],
        ),
        (
            r#"{"action":{"hold_button":{"button":"left"}}}"#,
            Value::Down(true),
            Value::Down(true),
            vec![],
        ),
    ] {
        let mut k = Kernel::new(1);
        let s = stream(&mut k, 0, 1);
        let j = issue(&mut k, s, cmd);
        let mut state = Inputs::default();
        state.begin(&k, &j, initial).unwrap();
        assert_eq!(state.reconcile(&k, Some(j.ticket), |_| current), expected);
    }
}

#[test]
fn a_refused_drag_leaves_no_button_layer_behind() {
    let mut k = Kernel::new(4);
    let mut state = Inputs::default();
    let issue_at = |k: &mut Kernel, s: Stream, cmd: &str, now: u64| -> Job {
        k.tool_chunk(s, 1, cmd.as_bytes(), true, now).unwrap();
        k.next_job(now).unwrap().unwrap()
    };
    // A higher-priority pointer layer is still on the stack (its job already
    // finished, the device state has not been reconciled yet).
    let a = stream(&mut k, 0, 1);
    let moved = issue(&mut k, a, MOVE);
    assert_eq!(
        state.begin(&k, &moved, Value::Position(0, 0)).unwrap(),
        Some(Change(Control::Pointer, Value::Position(1, 2)))
    );
    k.job_done(moved.ticket, true, 2).unwrap();

    // A lower-priority drag starts exactly where the pointer is. Its button
    // push would succeed; its pointer push is refused as Busy. The refusal
    // must not leave the button pressed in the state machine.
    let b = stream(&mut k, 1, 20);
    let drag = issue_at(
        &mut k,
        b,
        r#"{"action":{"drag":{"from_x":1,"from_y":2,"to_x":9,"to_y":9}}}"#,
        3,
    );
    assert_eq!(
        state.begin_drag(&k, &drag, Value::Down(false), Value::Position(1, 2)),
        Err(Refused::Busy)
    );
    k.job_done(drag.ticket, false, 4).unwrap();

    // A fresh hold of the left button has to find the baseline untouched:
    // nothing is down, so it is allowed to press it.
    let c = stream(&mut k, 2, 1);
    let hold = issue_at(
        &mut k,
        c,
        r#"{"action":{"hold_button":{"button":"left"}}}"#,
        5,
    );
    assert_eq!(
        state.begin(&k, &hold, Value::Down(false)).unwrap(),
        Some(Change(Control::Button(Button::Left), Value::Down(true)))
    );
}
