//! The extended device vocabulary: seven new actions, six object forms, their
//! builtin entries, rights and resource claims. The eleven original actions
//! keep their names, rights and claims.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    programs,
    entries::Builtin,
    input::{Button, Change, Control, Inputs, Refused, Value},
    tools::{Action, Error, Job, Status, Stream},
    triggers::Target,
};

/// One legacy slot with a model stream. `open_stream` stamps the round with
/// the kernel clock, so the tests advance `now` monotonically.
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

const NEW_ACTIONS: &[(&str, &str, Builtin)] = &[
    (
        r#"{"action":{"dbl_click":{"x":1,"y":2}}}"#,
        "DblClick { x: 1, y: 2 }",
        Builtin::DblClick,
    ),
    (
        r#"{"action":{"press":{"code":65}}}"#,
        "Press { code: 65 }",
        Builtin::Press,
    ),
    (
        r#"{"action":{"key_up":{"code":65}}}"#,
        "KeyUp { code: 65 }",
        Builtin::KeyUp,
    ),
    (
        r#"{"action":{"button_up":{"button":"left"}}}"#,
        "ButtonUp { button: Left }",
        Builtin::ButtonUp,
    ),
    (
        r#"{"action":{"drag":{"from_x":1,"from_y":2,"to_x":3,"to_y":4}}}"#,
        "Drag { from_x: 1, from_y: 2, to_x: 3, to_y: 4 }",
        Builtin::Drag,
    ),
    (
        r#"{"action":{"scroll":{"dx":0,"dy":120}}}"#,
        "Scroll { dx: 0, dy: 120 }",
        Builtin::Scroll,
    ),
    (
        r#"{"action":{"hover":{"x":5,"y":6}}}"#,
        "Hover { x: 5, y: 6 }",
        Builtin::Hover,
    ),
];

#[test]
fn seven_new_actions_keep_their_json_shape_and_refuse_unknown_fields() {
    let mut k = Kernel::new(1);
    let (_, s) = stream(&mut k, 0, Rights::ALL, 1);
    let mut now = 1;
    for (id, (cmd, shape, _)) in NEW_ACTIONS.iter().enumerate() {
        let job = issue(&mut k, s, id as u32 + 1, cmd, now);
        assert_eq!(format!("{:?}", job.action), *shape, "{cmd}");
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        now += 1;
    }
    for bad in [
        r#"{"action":{"scroll":{"dx":0,"dy":120,"z":1}}}"#,
        r#"{"action":{"press":{"code":65,"repeat":2}}}"#,
        r#"{"action":{"drag":{"from_x":1,"from_y":2,"to_x":3}}}"#,
        r#"{"action":{"hover":{"x":1,"y":2,"z":0}}}"#,
        r#"{"action":{"button_up":{"button":"wheel"}}}"#,
        r#"{"action":{"scroll":{"dx":"0","dy":120}}}"#,
        r#"{"action":{"dbl_click":{"x":1}}}"#,
        r#"{"action":{"key_up":{}}}"#,
    ] {
        assert_eq!(
            k.tool_chunk(s, 50, bad.as_bytes(), true, now),
            Err(Error::Invalid),
            "{bad}"
        );
    }
}

const OBJECT_FORMS: &[(&str, &str, Builtin)] = &[
    (
        r#"{"action":{"click_object":{"object":7}}}"#,
        "ClickObject { object: 7 }",
        Builtin::Click,
    ),
    (
        r#"{"action":{"dbl_click_object":{"object":7}}}"#,
        "DblClickObject { object: 7 }",
        Builtin::DblClick,
    ),
    (
        r#"{"action":{"fill_object":{"object":7,"text":"hi"}}}"#,
        "FillObject { object: 7, text: \"hi\" }",
        Builtin::Type,
    ),
    (
        r#"{"action":{"hover_object":{"object":7}}}"#,
        "HoverObject { object: 7 }",
        Builtin::Hover,
    ),
    (
        r#"{"action":{"scroll_object":{"object":7,"dx":0,"dy":120}}}"#,
        "ScrollObject { object: 7, dx: 0, dy: 120 }",
        Builtin::Scroll,
    ),
    (
        r#"{"action":{"drag_object":{"object":7,"to_x":3,"to_y":4}}}"#,
        "DragObject { object: 7, to_x: 3, to_y: 4 }",
        Builtin::Drag,
    ),
];

#[test]
fn object_forms_share_the_entry_and_the_claim_of_their_coordinate_form() {
    let mut k = Kernel::new(3);
    let (_, a) = stream(&mut k, 0, Rights::ALL, 1);
    let (b, sb) = stream(&mut k, 1, Rights::ALL, 1);
    let (_, c) = stream(&mut k, 2, Rights::ALL, 1);
    let mut now = 1;
    for (id, (cmd, shape, builtin)) in OBJECT_FORMS.iter().enumerate() {
        let job = issue(&mut k, a, id as u32 + 1, cmd, now);
        assert_eq!(format!("{:?}", job.action), *shape, "{cmd}");
        assert_eq!(job.action.builtin(), *builtin, "{cmd}");
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        now += 1;
    }
    // An object form and its coordinate form cannot run at the same time:
    // every one of the six claims what its coordinate form claims.
    for (object, coordinate) in [
        (OBJECT_FORMS[0].0, r#"{"action":{"click":{"x":1,"y":2}}}"#),
        (OBJECT_FORMS[1].0, r#"{"action":{"click":{"x":1,"y":2}}}"#),
        (OBJECT_FORMS[2].0, r#"{"action":{"type":{"text":"hi"}}}"#),
        (OBJECT_FORMS[3].0, r#"{"action":{"move":{"x":1,"y":2}}}"#),
        (OBJECT_FORMS[4].0, r#"{"action":{"move":{"x":1,"y":2}}}"#),
        (
            OBJECT_FORMS[5].0,
            r#"{"action":{"hold_button":{"button":"left"}}}"#,
        ),
    ] {
        now += 1;
        let id = 20 + now as u32;
        let first = issue(&mut k, a, id, object, now);
        now += 1;
        enqueue(&mut k, sb, id, coordinate, now);
        assert!(k.next_job(now).unwrap().is_none(), "{coordinate}");
        now += 1;
        k.job_done(first.ticket, true, now).unwrap();
        now += 1;
        let second = k.next_job(now).unwrap().unwrap();
        assert_eq!(second.source, b, "{coordinate}");
        now += 1;
        k.job_done(second.ticket, true, now).unwrap();
        now += 1;
    }
    // The object forms take the fields of their coordinate form and nothing else.
    for bad in [
        r#"{"action":{"click_object":{"object":7,"x":1}}}"#,
        r#"{"action":{"dbl_click_object":{"object":7,"button":"left"}}}"#,
        r#"{"action":{"fill_object":{"object":7}}}"#,
        r#"{"action":{"fill_object":{"object":7,"text":"hi","clear":true}}}"#,
        r#"{"action":{"hover_object":{"object":7,"x":1}}}"#,
        r#"{"action":{"scroll_object":{"object":7,"dx":0}}}"#,
        r#"{"action":{"scroll_object":{"object":7,"dx":0,"dy":1,"z":0}}}"#,
        r#"{"action":{"drag_object":{"object":7,"to_x":1}}}"#,
        r#"{"action":{"drag_object":{"object":"7","to_x":1,"to_y":2}}}"#,
    ] {
        assert_eq!(
            k.tool_chunk(a, 90, bad.as_bytes(), true, now),
            Err(Error::Invalid),
            "{bad}"
        );
    }
    // The kernel resolves no object: the adapter gets the object form itself.
    let job = issue(&mut k, c, 1, OBJECT_FORMS[0].0, now);
    assert!(matches!(job.action, Action::ClickObject { object: 7 }));
}

#[test]
fn every_new_action_needs_the_rights_of_its_entry() {
    use hyperreactor_kernel::triggers::{Event, Source, Trigger};
    let mut k = Kernel::new(10);
    let (_, poor) = stream(&mut k, 0, Rights::FIRE, 1);
    let (_, rich) = stream(&mut k, 1, Rights::FIRE | Rights::HID, 1);
    let mut now = 1;
    for (id, (cmd, _, builtin)) in NEW_ACTIONS.iter().enumerate() {
        let id = id as u32 + 1;
        assert_eq!(builtin.rights(), Rights::HID, "{cmd}");
        enqueue(&mut k, poor, id, cmd, now);
        assert!(k.next_job(now).unwrap().is_none(), "{cmd}");
        assert_eq!(k.status(poor, id), Some(Status::Denied), "{cmd}");
        now += 1;
        let job = issue(&mut k, rich, id, cmd, now);
        assert_eq!(job.action.builtin(), *builtin);
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        now += 1;
    }
    // The same names are Kernel Program entries. A call carries the arguments,
    // and a revoked call grant blocks the entry.
    let caller = k
        .register_trigger(
            2,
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
    let caller_turn = k.trigger(caller, Event::External, now, || true).unwrap();
    now += 1;
    for (slot, (name, args)) in [
        ("dbl_click", r#"{"x":1,"y":2}"#),
        ("press", r#"{"code":65}"#),
        ("key_up", r#"{"code":65}"#),
        ("button_up", r#"{"button":"left"}"#),
        ("drag", r#"{"from_x":1,"from_y":2,"to_x":3,"to_y":4}"#),
        ("scroll", r#"{"dx":0,"dy":120}"#),
        ("hover", r#"{"x":5,"y":6}"#),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(Target::Kernel(method)) = k.resolve(hyperreactor_kernel::entries::KERNEL_ID, name)
        else {
            panic!("{name} is not a Kernel Program entry");
        };
        let h = k
            .register_trigger(
                3 + slot,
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
            .call(&caller_turn, h, serde_json::from_str::<serde_json::Value>(args).unwrap(), now, |_, _| true, || panic!())
            .unwrap();
        // A Kernel Program invocation goes through the program lane like any other.
        k.enqueue_program(programs::Invocation { turn: child, event: 0 })
            .unwrap();
        let run = k
            .next_program(hyperreactor_kernel::entries::KERNEL_ID, now, |_| panic!())
            .unwrap();
        let s = k.invoke_kernel(run.turn, now).unwrap();
        let job = k.next_job(now).unwrap().unwrap();
        assert_eq!(job.action.builtin(), method, "{name} {args}");
        now += 1;
        k.job_done(job.ticket, true, now).unwrap();
        k.collect_result(s, Decision::Renew, serde_json::json!("ok"))
            .unwrap();
        now += 1;
        assert!(k.set_call_grant(caller, Target::Kernel(method), false));
        assert!(
            k.signal(&caller_turn, h, now, |_, _| true, || panic!())
                .is_none(),
            "{name}"
        );
    }
    k.fail(caller_turn);
}

#[test]
fn press_and_release_occupy_the_same_control_as_hold() {
    let mut k = Kernel::new(3);
    let mut state = Inputs::default();
    let (_, low) = stream(&mut k, 0, Rights::ALL, 5);
    let (peer, peer_stream) = stream(&mut k, 1, Rights::ALL, 5);
    let (_, high) = stream(&mut k, 2, Rights::ALL, 0);
    // The scheduler never runs a hold and a release of one key together.
    let hold = issue(&mut k, low, 1, r#"{"action":{"hold_key":{"code":87}}}"#, 1);
    enqueue(&mut k, peer_stream, 1, r#"{"action":{"key_up":{"code":87}}}"#, 2);
    assert!(k.next_job(2).unwrap().is_none());
    // The adapter sees both on the same control.
    assert_eq!(
        state.begin(&k, &hold, Value::Down(false)).unwrap(),
        Some(Change(Control::Key(87), Value::Down(true)))
    );
    // A more urgent release takes the control over, on the same control.
    let up = issue(&mut k, high, 1, r#"{"action":{"key_up":{"code":87}}}"#, 3);
    assert_eq!(
        state.begin(&k, &up, Value::Down(true)).unwrap(),
        Some(Change(Control::Key(87), Value::Down(false)))
    );
    k.job_done(up.ticket, true, 4).unwrap();
    k.job_done(hold.ticket, true, 4).unwrap();
    let peer_up = k.next_job(4).unwrap().unwrap();
    assert_eq!(peer_up.source, peer, "the equal-priority release waited");
    k.job_done(peer_up.ticket, true, 5).unwrap();
    // A press ends where it started: the control is occupied, nothing changes.
    let tap = issue(&mut k, high, 2, r#"{"action":{"press":{"code":82}}}"#, 6);
    assert_eq!(state.begin(&k, &tap, Value::Down(false)).unwrap(), None);
    k.job_done(tap.ticket, true, 7).unwrap();
    let press = issue(
        &mut k,
        low,
        2,
        r#"{"action":{"hold_button":{"button":"left"}}}"#,
        8,
    );
    assert_eq!(
        state.begin(&k, &press, Value::Down(false)).unwrap(),
        Some(Change(Control::Button(Button::Left), Value::Down(true)))
    );
    k.job_done(press.ticket, true, 9).unwrap();
    let release = issue(
        &mut k,
        high,
        3,
        r#"{"action":{"button_up":{"button":"left"}}}"#,
        10,
    );
    assert_eq!(
        state.begin(&k, &release, Value::Down(true)).unwrap(),
        Some(Change(Control::Button(Button::Left), Value::Down(false)))
    );
    k.job_done(release.ticket, true, 11).unwrap();
}

#[test]
fn drag_holds_pointer_and_left_button_scroll_and_hover_hold_pointer() {
    let mut k = Kernel::new(2);
    let mut state = Inputs::default();
    let (_, a) = stream(&mut k, 0, Rights::ALL, 1);
    let (_, b) = stream(&mut k, 1, Rights::ALL, 1);
    let drag = issue(
        &mut k,
        a,
        1,
        r#"{"action":{"drag":{"from_x":1,"from_y":2,"to_x":3,"to_y":4}}}"#,
        1,
    );
    // Neither the pointer nor the left button is free while the drag runs.
    enqueue(&mut k, b, 1, r#"{"action":{"move":{"x":9,"y":9}}}"#, 2);
    enqueue(
        &mut k,
        b,
        2,
        r#"{"action":{"hold_button":{"button":"left"}}}"#,
        2,
    );
    enqueue(&mut k, b, 3, r#"{"action":{"scroll":{"dx":0,"dy":1}}}"#, 2);
    enqueue(&mut k, b, 4, r#"{"action":{"click":{"x":1,"y":1}}}"#, 2);
    enqueue(&mut k, b, 5, r#"{"action":{"hold_key":{"code":87}}}"#, 2);
    // Only the independent key is free during the drag.
    let key = k.next_job(2).unwrap().unwrap();
    assert!(matches!(key.action, Action::HoldKey { code: 87 }));
    assert!(k.next_job(2).unwrap().is_none());
    // The single-control entry point refuses a drag; the pair entry point
    // needs the pointer still at the origin.
    assert_eq!(
        state.begin(&k, &drag, Value::Down(false)),
        Err(Refused::Invalid)
    );
    assert_eq!(
        state.begin_drag(&k, &drag, Value::Down(false), Value::Position(9, 9)),
        Err(Refused::ExternallyChanged)
    );
    assert_eq!(
        state
            .begin_drag(&k, &drag, Value::Down(false), Value::Position(1, 2))
            .unwrap(),
        [
            Some(Change(Control::Button(Button::Left), Value::Down(true))),
            Some(Change(Control::Pointer, Value::Position(3, 4))),
        ]
    );
    k.job_done(drag.ticket, true, 3).unwrap();
    // The adapter releases the two controls the drag held.
    state.reconcile(&k, Some(drag.ticket), |_| Value::Down(false));
    k.job_done(key.ticket, true, 3).unwrap();
    let mut freed = 1;
    while let Some(job) = k.next_job(4).unwrap() {
        k.job_done(job.ticket, true, 4).unwrap();
        freed += 1;
    }
    assert_eq!(freed, 5);
    // Scroll and hover move the pointer nowhere or to a point, and occupy it.
    let hover = issue(&mut k, a, 2, r#"{"action":{"hover":{"x":5,"y":6}}}"#, 5);
    assert_eq!(
        state.begin(&k, &hover, Value::Position(1, 2)).unwrap(),
        Some(Change(Control::Pointer, Value::Position(5, 6)))
    );
    k.job_done(hover.ticket, true, 6).unwrap();
    state.reconcile(&k, Some(hover.ticket), |_| Value::Position(5, 6));
    let scroll = issue(
        &mut k,
        a,
        3,
        r#"{"action":{"scroll":{"dx":0,"dy":120}}}"#,
        7,
    );
    assert_eq!(state.begin(&k, &scroll, Value::Position(5, 6)).unwrap(), None);
    assert_eq!(
        state.begin(&k, &scroll, Value::Down(false)),
        Err(Refused::Invalid)
    );
    k.job_done(scroll.ticket, true, 8).unwrap();
}

#[test]
fn the_eleven_original_entries_keep_their_names_and_rights() {
    let expected = [
        ("click", Rights::HID),
        ("hold_key", Rights::HID),
        ("hold_button", Rights::HID),
        ("move", Rights::HID),
        ("focus", Rights::HID),
        ("virtual_click", Rights::VIRTUAL),
        ("type", Rights::HID),
        ("speak", Rights::TTS),
        ("display", Rights::HUD),
        ("announce", Rights::TTS | Rights::HUD),
        ("capture", Rights::VIEW),
    ];
    for (name, rights) in expected {
        let method = Builtin::ALL
            .iter()
            .find(|b| b.name() == name)
            .unwrap_or_else(|| panic!("{name} is gone"));
        assert_eq!(method.rights(), rights, "{name}");
    }
    // Eighteen entries fit the blocked-entry mask, the originals first.
    assert!(Builtin::ALL.len() <= 32);
    assert_eq!(Builtin::ALL[0], Builtin::Click);
}
