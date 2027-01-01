//! Protocol parser tests: Functions, Compact and Symbols into intents.
//! No model, network or device is involved; every stream is synthetic.
use hyperreactor_kernel::{
    host::{
        intent::{
            EditOp, Effect, Intent, IntentKind, MAX_INTENTS, MAX_INTENT_BYTES, Op, Resource,
            Target, TrackMethod,
        },
        parser::{
            CompactParser, Event, FunctionsParser, ParseError, Parser, Step, SymbolsParser,
        },
    },
    inference::Protocol,
};
use serde_json::{Value, json};

fn fx(op: Op, target: Target, text: Option<&str>, count: Option<u32>) -> IntentKind {
    IntentKind::Effect(Effect::new(op, target, text.map(str::to_owned), count))
}

fn with_after(mut kind: IntentKind, after: &[u64]) -> IntentKind {
    if let IntentKind::Effect(e) = &mut kind {
        e.after = after.to_vec();
    }
    kind
}

/// Field-by-field comparison of one effect intent.
fn assert_effect(
    intent: &Intent,
    seq: u64,
    op: Op,
    target: Target,
    text: Option<&str>,
    count: Option<u32>,
    after: &[u64],
    resources: &[Resource],
) {
    assert_eq!(intent.seq, seq, "seq of {intent:?}");
    let Some(Effect {
        op: a_op,
        target: a_target,
        text: a_text,
        count: a_count,
        window: a_window,
        restore: a_restore,
        after: a_after,
        resources: a_resources,
        extra_resources: a_extra_resources,
    }) = intent.effect()
    else {
        panic!("expected an effect, got {intent:?}");
    };
    assert_eq!(*a_op, op, "op");
    assert_eq!(*a_target, target, "target");
    assert_eq!(a_text.as_deref(), text, "text");
    assert_eq!(*a_count, count, "count");
    assert_eq!(*a_window, None, "window");
    assert!(!*a_restore, "restore");
    assert_eq!(a_after.as_slice(), after, "after");
    assert_eq!(a_resources.as_slice(), resources, "resources");
    // Explicit classes beyond the operation's required ones are kept apart;
    // they are the only classes that become coarse kernel leases.
    let extra: Vec<Resource> = resources
        .iter()
        .copied()
        .filter(|class| !op.resources().contains(class))
        .collect();
    assert_eq!(a_extra_resources, &extra, "extra_resources");
}

fn seal(p: &mut FunctionsParser, seq: u64, id: &str, name: &str, arguments: &str) -> Step {
    p.feed(
        seq,
        &Event::FunctionArgsDone {
            call_id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        },
    )
}

fn item_done(item: Value) -> Event {
    Event::ItemDone(item)
}

/// Seal one command after a first click, so `after: [1]` is meaningful.
fn second(arguments: &str) -> Result<IntentKind, ParseError> {
    let mut p = FunctionsParser::new();
    assert!(
        seal(&mut p, 0, "a", "", r#"{"action":{"click":{"x":0,"y":0}}}"#).is_ok(),
        "the first command always seals"
    );
    let mut intents = seal(&mut p, 1, "b", "", arguments).into_result()?;
    assert_eq!(intents.len(), 1);
    Ok(intents.remove(0).kind)
}

fn first(arguments: &str) -> Result<IntentKind, ParseError> {
    let mut p = FunctionsParser::new();
    let mut intents = seal(&mut p, 0, "a", "", arguments).into_result()?;
    assert_eq!(intents.len(), 1);
    Ok(intents.remove(0).kind)
}

fn is_unsupported(result: Result<IntentKind, ParseError>) -> bool {
    matches!(result, Err(ParseError::Unsupported(_)))
}

// ---------------------------------------------------------------------------
// Functions: both existing shapes
// ---------------------------------------------------------------------------

#[test]
fn kernel_and_browser_shapes_yield_identical_intents() {
    use Op::*;
    use Resource::*;
    let table: &[(&str, &str, Op, Target, Option<&str>, &[Resource])] = &[
        (
            r#"{"action":{"click":{"x":1,"y":2}}}"#,
            r#"{"click":{"x":1,"y":2}}"#,
            Click,
            Target::Point { x: 1, y: 2 },
            None,
            &[Hid],
        ),
        (
            r#"{"action":{"move":{"x":-3,"y":4}}}"#,
            r#"{"move":{"x":-3,"y":4}}"#,
            Move,
            Target::Point { x: -3, y: 4 },
            None,
            &[Hid],
        ),
        (
            r#"{"action":{"move":{"x":1,"y":2,"restore":false}}}"#,
            r#"{"move":{"x":1,"y":2}}"#,
            Move,
            Target::Point { x: 1, y: 2 },
            None,
            &[Hid],
        ),
        (
            r#"{"action":{"move":{"x":1,"y":2,"restore":true}}}"#,
            r#"{"move":{"x":1,"y":2,"restore":true}}"#,
            Move,
            Target::Point { x: 1, y: 2 },
            None,
            &[Hid],
        ),
        (
            r#"{"action":{"hold_button":{"button":"left"}}}"#,
            r#"{"hold_button":{"text":"left"}}"#,
            HoldButton,
            Target::None,
            Some("left"),
            &[Hid],
        ),
        (
            r#"{"action":{"focus":{"window":7,"restore":true}}}"#,
            r#"{"focus":{"window":7,"restore":true}}"#,
            Focus,
            Target::None,
            None,
            &[Hid],
        ),
        (
            r#"{"action":{"virtual_click":{"window":7,"x":1,"y":2}}}"#,
            r#"{"virtual_click":{"window":7,"x":1,"y":2}}"#,
            VirtualClick,
            Target::Point { x: 1, y: 2 },
            None,
            &[Virtual],
        ),
        (
            r#"{"action":{"type":{"text":"hi"}}}"#,
            r#"{"fill":{"text":"hi"}}"#,
            Fill,
            Target::None,
            Some("hi"),
            &[Hid],
        ),
        (
            r#"{"action":{"speak":{"text":"hi"}}}"#,
            r#"{"speak":{"text":"hi"}}"#,
            Speak,
            Target::None,
            Some("hi"),
            &[Voice],
        ),
        (
            r#"{"action":{"display":{"text":"hi"}}}"#,
            r#"{"display":{"text":"hi"}}"#,
            Display,
            Target::None,
            Some("hi"),
            &[Hud],
        ),
        (
            r#"{"action":{"announce":{"text":"hi"}}}"#,
            r#"{"announce":{"text":"hi"}}"#,
            Announce,
            Target::None,
            Some("hi"),
            &[Voice, Hud],
        ),
        (
            r#"{"after":[1],"action":"capture"}"#,
            r#"{"after":[1],"look":true}"#,
            Capture,
            Target::None,
            None,
            &[View],
        ),
    ];
    for (kernel, browser, op, target, text, resources) in table {
        let from_kernel = second(kernel).unwrap_or_else(|e| panic!("{kernel}: {e}"));
        let from_browser = second(browser).unwrap_or_else(|e| panic!("{browser}: {e}"));
        assert_eq!(from_kernel, from_browser, "{kernel} vs {browser}");
        let IntentKind::Effect(e) = from_kernel else {
            panic!("{kernel}: not an effect");
        };
        assert_eq!(e.op, *op, "{kernel}: op");
        assert_eq!(e.target, *target, "{kernel}: target");
        assert_eq!(e.text.as_deref(), *text, "{kernel}: text");
        assert_eq!(e.count, None, "{kernel}: count");
        assert_eq!(e.resources.as_slice(), *resources, "{kernel}: resources");
        assert_eq!(
            e.after,
            if kernel.contains("after") { vec![1] } else { vec![] },
            "{kernel}: after"
        );
    }
}

#[test]
fn the_kernel_actions_map_to_effects() {
    use Op::*;
    use Resource::*;
    type Fields = (
        Op,
        Target,
        Option<&'static str>,
        Option<u64>,
        bool,
        &'static [Resource],
    );
    let table: &[(&str, Fields)] = &[
        (
            r#"{"action":{"click":{"x":1,"y":2}}}"#,
            (Click, Target::Point { x: 1, y: 2 }, None, None, false, &[Hid]),
        ),
        (
            r#"{"action":{"hold_button":{"button":"left"}}}"#,
            (HoldButton, Target::None, Some("left"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"hold_button":{"button":"right"}}}"#,
            (HoldButton, Target::None, Some("right"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"hold_button":{"button":"middle"}}}"#,
            (HoldButton, Target::None, Some("middle"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"hold_button":{"button":"x1"}}}"#,
            (HoldButton, Target::None, Some("x1"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"hold_button":{"button":"x2"}}}"#,
            (HoldButton, Target::None, Some("x2"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"move":{"x":1,"y":2}}}"#,
            (Move, Target::Point { x: 1, y: 2 }, None, None, false, &[Hid]),
        ),
        (
            r#"{"action":{"move":{"x":1,"y":2,"restore":false}}}"#,
            (Move, Target::Point { x: 1, y: 2 }, None, None, false, &[Hid]),
        ),
        (
            r#"{"action":{"move":{"x":1,"y":2,"restore":true}}}"#,
            (Move, Target::Point { x: 1, y: 2 }, None, None, true, &[Hid]),
        ),
        (
            r#"{"action":{"focus":{"window":7}}}"#,
            (Focus, Target::None, None, Some(7), false, &[Hid]),
        ),
        (
            r#"{"action":{"focus":{"window":7,"restore":true}}}"#,
            (Focus, Target::None, None, Some(7), true, &[Hid]),
        ),
        (
            r#"{"action":{"virtual_click":{"window":7,"x":1,"y":2}}}"#,
            (
                VirtualClick,
                Target::Point { x: 1, y: 2 },
                None,
                Some(7),
                false,
                &[Virtual],
            ),
        ),
        (
            r#"{"action":{"type":{"text":"hi"}}}"#,
            (Fill, Target::None, Some("hi"), None, false, &[Hid]),
        ),
        (
            r#"{"action":{"speak":{"text":"hi"}}}"#,
            (Speak, Target::None, Some("hi"), None, false, &[Voice]),
        ),
        (
            r#"{"action":{"display":{"text":"hi"}}}"#,
            (Display, Target::None, Some("hi"), None, false, &[Hud]),
        ),
        (
            r#"{"action":{"announce":{"text":"hi"}}}"#,
            (Announce, Target::None, Some("hi"), None, false, &[Voice, Hud]),
        ),
        (
            r#"{"action":"capture"}"#,
            (Capture, Target::None, None, None, false, &[View]),
        ),
    ];
    for (command, (op, target, text, window, restore, resources)) in table {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", "", command);
        assert!(step.is_ok(), "{command}: {:?}", step.error());
        let intent = &step.intents()[0];
        assert_eq!(intent.seq, 1, "{command}");
        let e = intent
            .effect()
            .unwrap_or_else(|| panic!("{command}: not an effect"));
        assert_eq!(e.op, *op, "{command}: op");
        assert_eq!(e.target, *target, "{command}: target");
        assert_eq!(e.text.as_deref(), *text, "{command}: text");
        assert_eq!(e.count, None, "{command}: count");
        assert_eq!(e.window, *window, "{command}: window");
        assert_eq!(e.restore, *restore, "{command}: restore");
        assert!(e.after.is_empty(), "{command}: after");
        assert_eq!(e.resources.as_slice(), *resources, "{command}: resources");
    }
    // The kernel's parameter names are also accepted under the operation key.
    for (alias, canonical) in [
        (
            r#"{"hold_key":{"key":"Enter"}}"#,
            r#"{"hold_key":{"text":"Enter"}}"#,
        ),
        (
            r#"{"hold_button":{"button":"right"}}"#,
            r#"{"hold_button":{"text":"right"}}"#,
        ),
    ] {
        assert_eq!(first(alias), first(canonical), "{alias}");
    }
    // `restore` and `window` keep their canonical form inside a macro step.
    assert_eq!(
        first(r#"{"define":"T2","code":"A","steps":[{"hold_key":{"key":"Enter"}},{"focus":{"window":7,"restore":true}}]}"#),
        Ok(IntentKind::Define {
            target: "T2".into(),
            code: "A".into(),
            steps: vec![
                json!({"hold_key": {"text": "Enter"}}),
                json!({"focus": {"window": 7, "restore": true}}),
            ],
        })
    );
}

#[test]
fn hold_key_takes_a_key_name_and_rejects_numeric_codes() {
    use Resource::Hid;
    for name in ["Enter", "a", "ArrowDown", "Shift", "F1", "3"] {
        for form in [
            format!(r#"{{"hold_key":{{"text":"{name}"}}}}"#),
            format!(r#"{{"hold_key":{{"key":"{name}"}}}}"#),
        ] {
            let mut p = FunctionsParser::new();
            let step = seal(&mut p, 0, "a", "", &form);
            assert!(step.is_ok(), "{form}: {:?}", step.error());
            let e = step.intents()[0].effect().expect("an effect");
            assert_eq!(e.op, Op::HoldKey, "{form}");
            assert_eq!(e.text.as_deref(), Some(name), "{form}");
            assert_eq!(e.target, Target::None, "{form}");
            assert_eq!(e.count, None, "{form}");
            assert_eq!(e.window, None, "{form}");
            assert!(!e.restore, "{form}");
            assert!(e.after.is_empty(), "{form}");
            assert_eq!(e.resources.as_slice(), &[Hid], "{form}");
        }
    }
    // The name is kept as written: no case or alias normalization.
    for name in ["enter", "ENTER", " a", "a ", "Arrow Down"] {
        assert_eq!(
            first(&format!(r#"{{"hold_key":{{"text":"{name}"}}}}"#)),
            Ok(fx(Op::HoldKey, Target::None, Some(name), None)),
            "{name}"
        );
    }
    // The kernel's numeric key code has no browser mapping.
    for command in [
        r#"{"action":{"hold_key":{"code":3}}}"#,
        r#"{"hold_key":{"code":3}}"#,
        r#"{"hold_key":{"code":0}}"#,
        r#"{"hold_key":{"code":255}}"#,
        r#"{"hold_key":{"code":256}}"#,
        r#"{"hold_key":{"code":-1}}"#,
        r#"{"hold_key":{"code":1.5}}"#,
        r#"{"hold_key":{"code":3.0}}"#,
    ] {
        let error = first(command).unwrap_err();
        assert!(
            matches!(error, ParseError::Unsupported(_)),
            "{command}: {error:?}"
        );
        assert!(
            error.to_string().contains("numeric key code"),
            "{command}: {error}"
        );
    }
    // A numeric name is still a name, not a key code.
    for command in [r#"{"hold_key":{"text":"3"}}"#, r#"{"hold_key":{"key":"3"}}"#] {
        assert_eq!(
            first(command),
            Ok(fx(Op::HoldKey, Target::None, Some("3"), None)),
            "{command}"
        );
    }
    // The tool name does not make a numeric code acceptable.
    let mut p = FunctionsParser::new();
    let step = seal(&mut p, 0, "a", "hold_key", r#"{"code":3}"#);
    assert!(matches!(step.error(), Some(ParseError::Unsupported(_))));
    // Empty and blank names are malformed.
    for command in [
        r#"{"hold_key":{"text":""}}"#,
        r#"{"hold_key":{"key":"   "}}"#,
        r#"{"hold_key":{"text":"\t"}}"#,
    ] {
        assert_eq!(first(command), Err(ParseError::Malformed), "{command}");
    }
}

#[test]
fn browser_aliases_equal_their_canonical_form() {
    let table: &[(&str, &str, IntentKind)] = &[
        (
            r#"{"click":3}"#,
            r#"{"click":{"id":3}}"#,
            fx(Op::Click, Target::Object { id: 3 }, None, None),
        ),
        (
            r#"{"fill":3,"text":"hi"}"#,
            r#"{"fill":{"id":3,"text":"hi"}}"#,
            fx(Op::Fill, Target::Object { id: 3 }, Some("hi"), None),
        ),
        (
            r#"{"any":[1,2,3],"count":1}"#,
            r#"{"any":{"ids":[1,2,3],"count":1}}"#,
            fx(
                Op::Any,
                Target::Set { ids: vec![1, 2, 3] },
                None,
                Some(1),
            ),
        ),
        (
            r#"{"track":5}"#,
            r#"{"track":{"id":5}}"#,
            fx(
                Op::Track,
                Target::Track {
                    id: 5,
                    method: TrackMethod::LastPosition,
                },
                None,
                None,
            ),
        ),
        (
            r#"{"track":5,"method":"constant_velocity"}"#,
            r#"{"track":{"id":5,"method":"constant_velocity"}}"#,
            fx(
                Op::Track,
                Target::Track {
                    id: 5,
                    method: TrackMethod::ConstantVelocity,
                },
                None,
                None,
            ),
        ),
        (
            r#"{"tg":"+"}"#,
            r#"{"tg":{"cmd":"+"}}"#,
            IntentKind::Manage { tg: "+".into() },
        ),
        (
            r#"{"run":"A"}"#,
            r#"{"macro":{"id":"A"}}"#,
            IntentKind::Macro {
                id: "A".into(),
                args: vec![],
            },
        ),
        (
            r#"{"emit":"T2","message":"go"}"#,
            r#"{"signal":{"to":"T2","payload":"go"}}"#,
            IntentKind::Signal {
                to: "T2".into(),
                payload: json!("go"),
            },
        ),
        (
            r#"{"sql":"SELECT 1"}"#,
            r#"{"sql":{"query":"SELECT 1"}}"#,
            IntentKind::Sql {
                query: "SELECT 1".into(),
                args: vec![],
            },
        ),
        (
            r#"{"program":"SELECT 1"}"#,
            r#"{"program":{"program":"SELECT 1"}}"#,
            IntentKind::Program {
                program: "SELECT 1".into(),
                function: None,
                args: vec![],
            },
        ),
        (
            r#"{"memory":"short note"}"#,
            r#"{"text":"short note"}"#,
            IntentKind::Text("short note".into()),
        ),
        (
            r#"{"wait":250}"#,
            r#"{"wait":{"ms":250}}"#,
            IntentKind::Wait,
        ),
        (r#"{"done":true}"#, r#"{"end":null}"#, IntentKind::End),
        (
            r#"{"look":true}"#,
            r#"{"capture":null}"#,
            fx(Op::Capture, Target::None, None, None),
        ),
        (
            r#"{"define":"T2","code":"A","steps":[{"look":true},{"emit":"T3","message":"x"}]}"#,
            r#"{"define":{"target":"T2","code":"A","steps":[{"capture":{}},{"signal":{"to":"T3","payload":"x"}}]}}"#,
            IntentKind::Define {
                target: "T2".into(),
                code: "A".into(),
                steps: vec![
                    json!({"capture": {}}),
                    json!({"signal": {"to": "T3", "payload": "x"}}),
                ],
            },
        ),
    ];
    for (alias, canonical, expected) in table {
        assert_eq!(&first(alias).unwrap(), expected, "{alias}");
        assert_eq!(&first(canonical).unwrap(), expected, "{canonical}");
    }
}

#[test]
fn every_browser_command_shape_maps_to_an_intent() {
    use Op::*;
    use Resource::*;
    let table: &[(&str, IntentKind)] = &[
        (
            r#"{"click":1}"#,
            fx(Click, Target::Object { id: 1 }, None, None),
        ),
        (
            r#"{"track":2,"method":"last_position"}"#,
            fx(
                Track,
                Target::Track {
                    id: 2,
                    method: TrackMethod::LastPosition,
                },
                None,
                None,
            ),
        ),
        (
            r#"{"fill":4,"text":""}"#,
            fx(Fill, Target::Object { id: 4 }, Some(""), None),
        ),
        (
            r#"{"any":[7,9],"count":1}"#,
            fx(Any, Target::Set { ids: vec![7, 9] }, None, Some(1)),
        ),
        (r#"{"wait":1}"#, IntentKind::Wait),
        (r#"{"look":true}"#, fx(Capture, Target::None, None, None)),
        (r#"{"memory":"note"}"#, IntentKind::Text("note".into())),
        (
            r#"{"tg":"set T1 {\"ms\":500}"}"#,
            IntentKind::Manage {
                tg: "set T1 {\"ms\":500}".into(),
            },
        ),
        (
            r#"{"run":"B"}"#,
            IntentKind::Macro {
                id: "B".into(),
                args: vec![],
            },
        ),
        (
            r#"{"emit":"T1","message":"stop"}"#,
            IntentKind::Signal {
                to: "T1".into(),
                payload: json!("stop"),
            },
        ),
        (
            r#"{"sql":"SELECT cp,pos,body FROM items LIMIT 3"}"#,
            IntentKind::Sql {
                query: "SELECT cp,pos,body FROM items LIMIT 3".into(),
                args: vec![],
            },
        ),
        (
            r#"{"edit":[{"Keep":2},{"Edit":[2,"summary"]},{"Delete":1}]}"#,
            IntentKind::Edit(vec![
                EditOp::Keep(2),
                EditOp::Edit(2, "summary".into()),
                EditOp::Delete(1),
            ]),
        ),
        (
            r#"{"define":"T2","code":"Z","steps":[]}"#,
            IntentKind::Define {
                target: "T2".into(),
                code: "Z".into(),
                steps: vec![],
            },
        ),
        (
            r#"{"program":"SELECT 1"}"#,
            IntentKind::Program {
                program: "SELECT 1".into(),
                function: None,
                args: vec![],
            },
        ),
        // Canonical forms with no browser counterpart.
        (
            r#"{"call":{"to":"P17","args":{"x":7}}}"#,
            IntentKind::Call {
                to: "P17".into(),
                args: json!({"x": 7}),
            },
        ),
        (
            r#"{"reply":{"ok":true}}"#,
            IntentKind::Reply {
                value: json!({"ok": true}),
            },
        ),
        (r#"{"renew":null}"#, IntentKind::Renew),
        (
            r#"{"press":{"text":"Enter"}}"#,
            fx(Press, Target::None, Some("Enter"), None),
        ),
        (
            r#"{"key_down":{"text":"Shift"}}"#,
            fx(KeyDown, Target::None, Some("Shift"), None),
        ),
        (
            r#"{"key_up":{"text":"Shift"}}"#,
            fx(KeyUp, Target::None, Some("Shift"), None),
        ),
        (
            r#"{"dblclick":{"x":1,"y":2}}"#,
            fx(DblClick, Target::Point { x: 1, y: 2 }, None, None),
        ),
        (
            r#"{"drag":{"id":2}}"#,
            fx(Drag, Target::Object { id: 2 }, None, None),
        ),
        (
            r#"{"scroll":{"x":0,"y":120}}"#,
            fx(Scroll, Target::Point { x: 0, y: 120 }, None, None),
        ),
        (
            r#"{"hover":{"id":2}}"#,
            fx(Hover, Target::Object { id: 2 }, None, None),
        ),
        (
            r#"{"macro":{"id":"7","args":[1,"a"]}}"#,
            IntentKind::Macro {
                id: "7".into(),
                args: vec![json!(1), json!("a")],
            },
        ),
        (
            r#"{"sql":{"query":"SELECT 1 WHERE x = ?1","args":[3]}}"#,
            IntentKind::Sql {
                query: "SELECT 1 WHERE x = ?1".into(),
                args: vec![json!(3)],
            },
        ),
        (
            r#"{"program":{"id":17,"function":"predict","args":[7]}}"#,
            IntentKind::Program {
                program: "17".into(),
                function: Some("predict".into()),
                args: vec![json!(7)],
            },
        ),
        // The end marker closes the round, so it comes last.
        (r#"{"done":true}"#, IntentKind::End),
    ];
    let mut p = FunctionsParser::new();
    for (i, (command, expected)) in table.iter().enumerate() {
        let step = seal(&mut p, i as u64, &format!("c{i}"), "", command);
        assert!(step.is_ok(), "{command}: {:?}", step.error());
        assert_eq!(step.intents().len(), 1, "{command}");
        let intent = &step.intents()[0];
        assert_eq!(intent.seq, i as u64 + 1, "{command}: seq");
        assert_eq!(&intent.kind, expected, "{command}");
    }
    // Resource classes of the two target-selection modes.
    let mut q = FunctionsParser::new();
    let any = seal(&mut q, 0, "a", "", r#"{"any":[1,2],"count":1}"#);
    assert_effect(
        &any.intents()[0],
        1,
        Any,
        Target::Set { ids: vec![1, 2] },
        None,
        Some(1),
        &[],
        &[Hid, View],
    );
}

// ---------------------------------------------------------------------------
// Functions: streaming, sealing and replay
// ---------------------------------------------------------------------------

#[test]
fn nothing_is_emitted_until_the_arguments_are_complete() {
    let mut p = FunctionsParser::new();
    let added = Event::ItemAdded(json!({
        "type": "response.output_item.added",
        "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "click", "arguments": ""}
    }));
    assert!(p.feed(0, &added).intents().is_empty());
    for (seq, delta) in [r#"{"x":1,"#, r#""y":2}"#].into_iter().enumerate() {
        let step = p.feed(
            seq as u64 + 1,
            &Event::FunctionArgsDelta {
                call_id: "fc_1".into(),
                delta: delta.into(),
            },
        );
        assert!(step.is_ok() && step.intents().is_empty(), "partial {delta}");
    }
    // Text and reasoning between the tool call chunks never produce intents.
    assert!(p.feed(3, &Event::TextDelta("clicking now".into())).intents().is_empty());
    assert!(
        p.feed(4, &Event::ReasoningDelta(r#"{"click":{"x":9,"y":9}}"#.into()))
            .intents()
            .is_empty()
    );
    assert!(
        p.feed(
            5,
            &Event::Other {
                event: "response.output_text.done".into(),
                data: json!({"text": "C 1 2;"}),
            }
        )
        .intents()
        .is_empty()
    );
    assert!(
        p.feed(6, &item_done(json!({"type": "message", "content": [{"type": "output_text", "text": "done"}]})))
            .intents()
            .is_empty()
    );
    // The transport keys arguments by item id; the completion names the call id.
    let done = p.feed(
        7,
        &Event::FunctionArgsDone {
            call_id: "call_1".into(),
            name: String::new(),
            arguments: r#"{"x":1,"y":2}"#.into(),
        },
    );
    assert!(done.is_ok(), "{:?}", done.error());
    assert_eq!(done.intents().len(), 1);
    assert_effect(
        &done.intents()[0],
        1,
        Op::Click,
        Target::Point { x: 1, y: 2 },
        None,
        None,
        &[],
        &[Resource::Hid],
    );
    let end = p.feed(8, &Event::Completed { usage: None });
    assert_eq!(end.intents().len(), 1);
    assert_eq!(end.intents()[0].kind, IntentKind::End);
    assert_eq!(end.intents()[0].seq, 2);
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn responses_function_call_items_cover_actions_and_rejections() {
    let mut parser = FunctionsParser::new();

    let first = parser.feed(
        0,
        &item_done(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "click",
                "arguments": r#"{"x":1,"y":2}"#,
            }
        })),
    );
    assert!(first.is_ok(), "{:?}", first.error());
    assert_effect(
        &first.intents()[0],
        1,
        Op::Click,
        Target::Point { x: 1, y: 2 },
        None,
        None,
        &[],
        &[Resource::Hid],
    );

    let second = parser.feed(
        1,
        &item_done(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_2",
                "call_id": "call_2",
                "name": "click",
                "arguments": r#"{"x":3,"y":4}"#,
            }
        })),
    );
    assert!(second.is_ok(), "{:?}", second.error());
    assert_effect(
        &second.intents()[0],
        2,
        Op::Click,
        Target::Point { x: 3, y: 4 },
        None,
        None,
        &[],
        &[Resource::Hid],
    );

    let text = parser.feed(
        2,
        &item_done(json!({
            "type": "response.output_text.done",
            "item": {"type": "message", "content": [{"type": "output_text", "text": "done"}]}
        })),
    );
    assert!(text.is_ok(), "{:?}", text.error());
    assert!(text.intents().is_empty());

    let mut missing_identity = FunctionsParser::new();
    let missing = missing_identity.feed(
        0,
        &item_done(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "name": "click",
                "arguments": r#"{"x":1,"y":2}"#,
            }
        })),
    );
    assert_eq!(missing.error(), Some(&ParseError::Malformed));
    assert!(missing.intents().is_empty());

    let mut wrong_arguments = FunctionsParser::new();
    let wrong = wrong_arguments.feed(
        0,
        &item_done(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "call_id": "call_3",
                "name": "click",
                "arguments": {"x": 1, "y": 2},
            }
        })),
    );
    assert_eq!(wrong.error(), Some(&ParseError::Malformed));
    assert!(wrong.intents().is_empty());
}

#[test]
fn a_sealed_item_needs_a_nonempty_identity_for_its_receipt() {
    for id in ["", "   "] {
        let mut parser = FunctionsParser::new();
        let step = seal(&mut parser, 0, id, "click", r#"{"x":1,"y":2}"#);
        assert!(step.intents().is_empty());
        assert_eq!(step.error(), Some(&ParseError::Malformed));
    }
}

#[test]
fn a_sealed_item_cannot_be_rebound_to_a_second_call() {
    let args = r#"{"x":1,"y":2}"#;
    for announced in [false, true] {
        let mut parser = FunctionsParser::new();
        if announced {
            let added = Event::ItemAdded(json!({
                "type":"function_call","id":"fc_1","call_id":"call_1","name":"click"
            }));
            assert!(parser.feed(1, &added).is_ok());
        }
        let first = seal(&mut parser, 2, "fc_1", "click", args);
        assert_eq!(first.intents().len(), 1);
        let rebound = item_done(json!({
            "type":"function_call","id":"fc_1","call_id":"call_2","name":"click","arguments":args
        }));
        let next = parser.feed(3, &rebound);
        assert!(
            next.intents().is_empty(),
            "unexpected second action for announced={announced}"
        );
        assert_eq!(next.error(), Some(&ParseError::Conflict));
    }
}

#[test]
fn a_sealed_call_is_never_emitted_twice() {
    let arguments = r#"{"action":{"speak":{"text":"hello"}}}"#;
    let item = json!({"type": "function_call", "call_id": "c1", "name": "", "arguments": arguments});
    let mut p = FunctionsParser::new();
    assert_eq!(seal(&mut p, 4, "c1", "", arguments).intents().len(), 1);
    // Same event again under the same and an older sequence number.
    assert!(seal(&mut p, 4, "c1", "", arguments).intents().is_empty());
    assert!(seal(&mut p, 3, "c1", "", arguments).intents().is_empty());
    // The item that carries the same call arrives under a new sequence number.
    assert!(p.feed(5, &item_done(item.clone())).intents().is_empty());
    // Whole event data with the item nested.
    assert!(
        p.feed(6, &item_done(json!({"type": "response.output_item.done", "item": item})))
            .intents()
            .is_empty()
    );
    assert!(p.feed(7, &Event::Completed { usage: None }).is_ok());
    assert_eq!(p.finish(), Ok(()));

    // A replay with different content is a conflict, not a second intent.
    let mut q = FunctionsParser::new();
    assert_eq!(seal(&mut q, 0, "c1", "", arguments).intents().len(), 1);
    let step = seal(&mut q, 1, "c1", "", r#"{"action":{"speak":{"text":"other"}}}"#);
    assert!(step.intents().is_empty(), "the call was already sealed");
    assert_eq!(step.error(), Some(&ParseError::Conflict));
    assert_eq!(seal(&mut q, 2, "c2", "", arguments).error(), Some(&ParseError::Closed));

    // Deltas that disagree with the sealed arguments are a conflict too.
    let mut r = FunctionsParser::new();
    assert!(r.args_delta(0, "c1", br#"{"action":{"speak":{"text":"a"}}"#).is_ok());
    let step = seal(&mut r, 1, "c1", "", r#"{"action":{"speak":{"text":"ab"}}}"#);
    assert_eq!(step.error(), Some(&ParseError::Conflict));

    // Deltas after the call was sealed: a fragment of the sealed arguments
    // is ignored, different content is a conflict.
    let mut s = FunctionsParser::new();
    assert_eq!(seal(&mut s, 0, "c1", "", arguments).intents().len(), 1);
    assert!(s.args_delta(1, "c1", br#""hello""#).is_ok());
    assert!(s.args_delta(2, "c1", arguments.as_bytes()).is_ok());
    let step = s.args_delta(3, "c1", br#"{"action":{"speak":{"text":"b"}}}"#);
    assert!(step.intents().is_empty());
    assert_eq!(step.error(), Some(&ParseError::Conflict));
}

#[test]
fn tool_names_resolve_and_must_agree_with_the_command() {
    let mut p = FunctionsParser::new();
    let tg = seal(&mut p, 0, "a", "tg", r#"{"cmd":"+"}"#);
    assert_eq!(tg.intents()[0].kind, IntentKind::Manage { tg: "+".into() });
    let named = seal(&mut p, 1, "b", "click", r#"{"x":1,"y":2}"#);
    assert_effect(
        &named.intents()[0],
        2,
        Op::Click,
        Target::Point { x: 1, y: 2 },
        None,
        None,
        &[],
        &[Resource::Hid],
    );
    // A wrapper tool the parser does not know may carry any complete command.
    let wrapped = seal(&mut p, 2, "c", "act", r#"{"after":[1],"look":true}"#);
    assert_eq!(
        wrapped.intents()[0].kind,
        with_after(fx(Op::Capture, Target::None, None, None), &[1])
    );
    let note = seal(&mut p, 3, "d", "act", r#"{"text":"note"}"#);
    assert_eq!(note.intents()[0].kind, IntentKind::Text("note".into()));
    let mismatch = seal(&mut p, 4, "e", "speak", r#"{"action":{"click":{"x":1,"y":2}}}"#);
    assert_eq!(mismatch.error(), Some(&ParseError::ToolMismatch));
}

#[test]
fn drag_needs_exactly_one_source_and_a_complete_destination() {
    for (native, canonical, target) in [
        (
            r#"{"action":{"drag":{"from_x":-1,"from_y":2,"to_x":3,"to_y":4}}}"#,
            r#"{"drag":{"from_x":-1,"from_y":2,"to_x":3,"to_y":4}}"#,
            Target::Drag { from_x: -1, from_y: 2, to_x: 3, to_y: 4 },
        ),
        (
            r#"{"action":{"drag_object":{"object":7,"to_x":3,"to_y":4}}}"#,
            r#"{"drag":{"id":7,"to_x":3,"to_y":4}}"#,
            Target::DragObject { id: 7, to_x: 3, to_y: 4 },
        ),
    ] {
        let expected = fx(Op::Drag, target, None, None);
        assert_eq!(first(native), Ok(expected.clone()));
        assert_eq!(first(canonical), Ok(expected));
        let step = first(&format!(r#"{{"define":"T2","code":"A","steps":[{native}]}}"#));
        assert_eq!(step, Ok(IntentKind::Define {
            target: "T2".into(),
            code: "A".into(),
            steps: vec![serde_json::from_str(canonical).unwrap()],
        }));
    }
    for malformed in [
        r#"{"drag":{"to_x":3,"to_y":4}}"#,
        r#"{"drag":{"id":0,"to_x":3,"to_y":4}}"#,
        r#"{"drag":{"id":1,"to_x":3}}"#,
        r#"{"drag":{"id":1,"to_x":3,"to_y":4,"from_y":2}}"#,
        r#"{"drag":{"id":1,"from_x":1,"from_y":2,"to_x":3,"to_y":4}}"#,
        r#"{"drag":{"from_x":1,"to_x":3,"to_y":4}}"#,
        r#"{"drag":{"from_x":1,"from_y":2,"to_x":3,"to_y":4.5}}"#,
        r#"{"drag":{"from_x":1,"from_y":2,"to_x":2147483648,"to_y":4}}"#,
        r#"{"action":{"drag":{"from_x":1.0,"from_y":2,"to_x":3,"to_y":4}}}"#,
        r#"{"action":{"drag_object":{"object":0,"to_x":3,"to_y":4}}}"#,
        r#"{"action":{"drag_object":{"object":1,"to_x":3,"to_y":4,"other":0}}}"#,
    ] {
        assert_eq!(first(malformed), Err(ParseError::Malformed), "{malformed}");
    }
    assert_eq!(
        first(r#"{"drag":{"id":1,"to_x":3,"to_y":4},"resources":["voice"]}"#),
        Err(ParseError::Resource),
    );
}

#[test]
fn a_tool_named_after_an_operation_takes_its_own_parameters() {
    use Op::*;
    // One accepted call for every tool name whose parameters include `text`,
    // plus the Ring 2 selector tool `run`.
    let accepted: &[(&str, &str, IntentKind)] = &[
        ("speak", r#"{"text":"hi"}"#, fx(Speak, Target::None, Some("hi"), None)),
        (
            "fill",
            r#"{"id":3,"text":"hi"}"#,
            fx(Fill, Target::Object { id: 3 }, Some("hi"), None),
        ),
        (
            "fill",
            r#"{"x":-4,"y":12,"text":"hi"}"#,
            fx(Fill, Target::Point { x: -4, y: 12 }, Some("hi"), None),
        ),
        ("press", r#"{"text":"Enter"}"#, fx(Press, Target::None, Some("Enter"), None)),
        ("key_down", r#"{"text":"Shift"}"#, fx(KeyDown, Target::None, Some("Shift"), None)),
        ("key_up", r#"{"text":"Shift"}"#, fx(KeyUp, Target::None, Some("Shift"), None)),
        ("display", r#"{"text":"x"}"#, fx(Display, Target::None, Some("x"), None)),
        ("announce", r#"{"text":"x"}"#, fx(Announce, Target::None, Some("x"), None)),
        ("hold_key", r#"{"text":"Enter"}"#, fx(HoldKey, Target::None, Some("Enter"), None)),
        ("hold_key", r#"{"key":"Enter"}"#, fx(HoldKey, Target::None, Some("Enter"), None)),
        (
            "hold_button",
            r#"{"text":"left"}"#,
            fx(HoldButton, Target::None, Some("left"), None),
        ),
        (
            "hold_button",
            r#"{"button":"left"}"#,
            fx(HoldButton, Target::None, Some("left"), None),
        ),
        (
            "run",
            r#"{"op":"T1"}"#,
            IntentKind::Macro {
                id: "T1".into(),
                args: vec![],
            },
        ),
    ];
    for (name, arguments, expected) in accepted {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", name, arguments);
        assert!(step.is_ok(), "{name} {arguments}: {:?}", step.error());
        assert_eq!(step.intents().len(), 1, "{name} {arguments}");
        assert_eq!(&step.intents()[0].kind, expected, "{name} {arguments}");
    }
    // The same names reject a parameter that is not theirs.
    let rejected: &[(&str, &str, ParseError)] = &[
        ("speak", r#"{"text":1}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","id":0}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","x":1}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","y":1}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","x":1,"y":2,"id":3}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","x":1,"y":2.5}"#, ParseError::Malformed),
        ("fill", r#"{"text":"hi","x":2147483648,"y":2}"#, ParseError::Malformed),
        ("fill", r#"{"x":1,"y":2}"#, ParseError::Malformed),
        ("press", r#"{"text":""}"#, ParseError::Malformed),
        ("key_down", r#"{"key":"Shift"}"#, ParseError::Malformed),
        ("key_up", r#"{"text":"Shift","x":1}"#, ParseError::Malformed),
        ("display", r#"{"text":"x","id":1}"#, ParseError::Malformed),
        ("announce", r#"{"text":""}"#, ParseError::Malformed),
        (
            "hold_key",
            r#"{"code":3}"#,
            ParseError::Unsupported(
                "numeric key code has no browser mapping; use a key name",
            ),
        ),
        ("hold_button", r#"{"text":"up"}"#, ParseError::Malformed),
        ("run", r#"{"op":""}"#, ParseError::Malformed),
        ("run", r#"{"op":3}"#, ParseError::Malformed),
        ("run", r#"{"op":"T1","x":1}"#, ParseError::Malformed),
        ("run", r#"{}"#, ParseError::Malformed),
    ];
    for (name, arguments, expected) in rejected {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", name, arguments);
        assert!(step.intents().is_empty(), "{name} {arguments}");
        assert_eq!(step.error(), Some(expected), "{name} {arguments}");
    }
    // A known tool name still rejects a complete command of another
    // operation, and accepts one of its own.
    let mut p = FunctionsParser::new();
    let step = seal(&mut p, 0, "a", "fill", r#"{"click":3}"#);
    assert_eq!(step.error(), Some(&ParseError::ToolMismatch));
    let mut q = FunctionsParser::new();
    let step = seal(&mut q, 0, "a", "speak", r#"{"speak":{"text":"hi"}}"#);
    assert!(step.is_ok(), "{:?}", step.error());
    assert_eq!(step.intents()[0].kind, fx(Speak, Target::None, Some("hi"), None));
}

#[test]
fn functions_macro_reference_matches_published_labels_and_positive_versions() {
    let max = "x".repeat(64);
    for id in [
        "click_t2",
        "run-task.v1@7",
        &max,
        &format!("{max}@4294967295"),
    ] {
        let args = json!({"id":id,"args":["input",1]});
        let mut parser = FunctionsParser::new();
        let intents = seal(&mut parser, 0, "m", "macro", &args.to_string())
            .into_result()
            .unwrap();
        assert_eq!(intents.len(), 1);
        assert_eq!(
            intents[0].kind,
            IntentKind::Macro {
                id: id.into(),
                args: vec![json!("input"), json!(1)]
            }
        );
        assert_eq!(
            first(&json!({"macro":args}).to_string()).unwrap(),
            intents[0].kind
        );
    }
}

#[test]
fn functions_macro_reference_rejects_bad_pins_and_extra_fields() {
    for id in [
        "",
        "@2",
        "a@",
        "a@0",
        "a@01",
        "a@+1",
        "a@-1",
        "a@v1",
        "a@1@2",
        "a@4294967296",
        "a@ 1",
        "a/b",
        "a b",
        "a\\b",
        "a:1",
        &"a".repeat(65),
    ] {
        let result = first(&json!({"macro":{"id":id}}).to_string());
        assert_eq!(result, Err(ParseError::Malformed), "{id}");
    }
    for args in [
        json!({"id":"a","version":1}),
        json!({"id":"a","arg":[1]}),
        json!({"id":"a","args":null}),
    ] {
        let mut parser = FunctionsParser::new();
        assert!(
            matches!(
                seal(&mut parser, 0, "m", "macro", &args.to_string()).into_result(),
                Err(ParseError::Malformed)
            ),
            "{args}"
        );
    }
}

#[test]
fn edit_tool_schema_is_an_argument_object_with_required_ops_array() {
    let tools = hyperreactor_kernel::host::assembly::core_tools();
    let edit = tools
        .iter()
        .find(|tool| tool["name"] == "edit")
        .expect("the edit function tool is installed");
    assert_eq!(edit["type"], "function");
    assert_eq!(
        edit["description"],
        r#"Edit the committed context branch. Pass a non-empty `ops` array; each item is exactly one canonical operation object with exactly one key: {"Keep":N} keeps N context units; {"Delete":N} deletes N context units; {"Edit":[N,"text"]} replaces N context units with replacement text. N must be a positive integer (>= 1); keys are exact and case-sensitive. Each item is a single-key map, not a wrapper such as {"op":"Keep"}. Example: {"ops":[{"Keep":2},{"Delete":1},{"Edit":[2,"replacement text"]}]}."#
    );
    assert_eq!(
        edit["parameters"],
        json!({
            "type": "object",
            "properties": {
                "ops": {
                    "type": "array",
                    "description": r#"Ordered non-empty list of edit operations. Each item is exactly one of {"Keep":N}, {"Delete":N}, or {"Edit":[N,"text"]} with exact capitalized key names. N is a positive integer (>= 1)."#,
                    "items": {
                        "type": "object",
                        "description": r#"Exactly one canonical edit operation with exactly one key: {"Keep":N} keeps N units, {"Delete":N} deletes N units, or {"Edit":[N,"text"]} replaces N units with the given text. N is a positive integer (>= 1). Use one of these single-key shapes per object, never a wrapper like {"op":"Keep"}. The examples show all three valid shapes."#,
                        "examples": [
                            {"Keep": 2},
                            {"Delete": 1},
                            {"Edit": [2, "replacement text"]},
                        ],
                    },
                },
            },
            "required": ["ops"],
            "additionalProperties": false,
        }),
        "providers require function arguments to be described by an object schema: {edit}"
    );
    // These are annotations only: the outer object/required ops contract is
    // unchanged and no schema combinator is needed to make the three canonical
    // single-key shapes discoverable. The examples themselves must be valid
    // edit operations accepted by the same parser (which still independently
    // rejects malformed shapes, below).
    let ops = &edit["parameters"]["properties"]["ops"];
    assert!(ops["items"].get("oneOf").is_none(), "do not rely on a provider-sensitive union: {ops}");
    assert!(ops["items"].get("anyOf").is_none(), "do not rely on a provider-sensitive union: {ops}");
    let examples = ops["items"]["examples"].as_array().expect("canonical examples");
    let mut p = FunctionsParser::new();
    let step = seal(&mut p, 0, "a", "edit", &json!({"ops": examples}).to_string());
    assert!(step.is_ok(), "schema examples are valid canonical operations: {:?}", step.error());
    assert_eq!(
        step.intents()[0].kind,
        IntentKind::Edit(vec![EditOp::Keep(2), EditOp::Delete(1), EditOp::Edit(2, "replacement text".into())]),
        "the schema examples mean exactly what their descriptions say"
    );
}

#[test]
fn edit_function_arguments_accept_the_object_shape_and_legacy_array() {
    let expected = IntentKind::Edit(vec![
        EditOp::Keep(2),
        EditOp::Edit(2, "summary".into()),
        EditOp::Delete(1),
    ]);
    for arguments in [
        r#"{"ops":[{"Keep":2},{"Edit":[2,"summary"]},{"Delete":1}]}"#,
        r#"[{"Keep":2},{"Edit":[2,"summary"]},{"Delete":1}]"#,
        r#"{"edit":[{"Keep":2},{"Edit":[2,"summary"]},{"Delete":1}]}"#,
    ] {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", "edit", arguments);
        assert!(step.is_ok(), "{arguments}: {:?}", step.error());
        assert_eq!(step.intents().len(), 1, "{arguments}");
        assert_eq!(step.intents()[0].kind, expected, "{arguments}");
    }
}

#[test]
fn malformed_edit_object_ops_and_extra_keys_remain_malformed() {
    for arguments in [
        r#"{}"#,
        r#"{"ops":null}"#,
        r#"{"ops":[]}"#,
        r#"{"ops":"not-an-array"}"#,
        r#"{"ops":{"Keep":1}}"#,
        r#"{"ops":[{"Keep":0}]}"#,
        r#"{"ops":[{"Keep":1.5}]}"#,
        r#"{"ops":[{"Keep":1,"Delete":2}]}"#,
        r#"{"ops":[{"Edit":[1]}]}"#,
        r#"{"ops":[{"Edit":[1,2]}]}"#,
        r#"{"ops":[{"keep":1}]}"#,
        // The observed natural-language failure used an `op` wrapper and
        // lowercase string names; schema discoverability must not make this
        // malformed shape acceptable.
        r#"{"ops":[{"op":"Keep"},{"op":"Keep"},{"op":"Delete"}]}"#,
        r#"{"ops":[{"Keep":1}],"extra":true}"#,
        r#"{"ops":[{"Keep":1}],"text":"x"}"#,
        r#"{"edit":{"ops":[{"Keep":1}]}}"#,
    ] {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", "edit", arguments);
        assert!(step.intents().is_empty(), "{arguments}");
        assert_eq!(step.error(), Some(&ParseError::Malformed), "{arguments}");
    }
    // `after` is the existing command-level field, not an edit parameter. An
    // edit cannot carry it; keep the parser's pre-existing error class.
    let mut p = FunctionsParser::new();
    let step = seal(&mut p, 0, "a", "edit", r#"{"ops":[{"Keep":1}],"after":[1]}"#);
    assert_eq!(
        step.error(),
        Some(&ParseError::Unsupported("after is only valid on an effect"))
    );
}

#[test]
fn custom_tool_call_items_are_rejected() {
    let item = json!({"type": "custom_tool_call", "call_id": "c1", "name": "x", "input": "{}"});
    let mut p = FunctionsParser::new();
    let added = p.feed(0, &Event::ItemAdded(item.clone()));
    assert!(added.intents().is_empty());
    assert!(matches!(added.error(), Some(ParseError::Unsupported(_))));
    let mut q = FunctionsParser::new();
    let done = q.feed(0, &item_done(item));
    assert!(done.intents().is_empty());
    assert!(matches!(done.error(), Some(ParseError::Unsupported(_))));
    // A text protocol rejects it as a tool event.
    let mut c = CompactParser::new();
    let step = c.feed(0, &item_done(json!({"type": "custom_tool_call"})));
    assert_eq!(step.error(), Some(&ParseError::UnexpectedEvent));
}

#[test]
fn text_tools_take_the_text_itself() {
    for name in ["text", "memory"] {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", name, r#"{"text":"hi"}"#);
        assert!(step.is_ok(), "{name}: {:?}", step.error());
        assert_eq!(step.intents()[0].kind, IntentKind::Text("hi".into()), "{name}");
        let mut q = FunctionsParser::new();
        let step = seal(&mut q, 0, "a", name, r#"{"text":""}"#);
        assert_eq!(step.intents()[0].kind, IntentKind::Text(String::new()), "{name}");
    }
    for (name, arguments) in [
        ("text", r#"{"text":1}"#),
        ("memory", r#"{"text":null}"#),
        ("text", r#"{"text":"a","x":1}"#),
        ("memory", r#"{"x":1}"#),
        ("text", r#"{"text":"a","after":[]}"#),
        ("memory", r#"{"text":"a","resources":[]}"#),
    ] {
        let mut p = FunctionsParser::new();
        let step = seal(&mut p, 0, "a", name, arguments);
        assert!(step.intents().is_empty(), "{name} {arguments}");
        assert_eq!(step.error(), Some(&ParseError::Malformed), "{name} {arguments}");
    }
}

#[test]
fn an_open_call_or_a_missing_completion_leaves_the_stream_incomplete() {
    let mut p = FunctionsParser::new();
    assert!(p.args_delta(0, "c1", br#"{"action":"cap"#).is_ok());
    let step = p.feed(1, &Event::Completed { usage: None });
    assert_eq!(step.error(), Some(&ParseError::Incomplete));
    assert!(step.intents().is_empty());

    let mut q = FunctionsParser::new();
    assert!(seal(&mut q, 0, "c1", "", r#"{"action":"capture"}"#).is_ok());
    assert_eq!(q.finish(), Err(ParseError::Incomplete));
    assert!(q.feed(1, &Event::Completed { usage: None }).is_ok());
    assert_eq!(q.finish(), Ok(()));

    let mut r = FunctionsParser::new();
    let failed = r.feed(0, &Event::Failed { error: "truncated".into() });
    assert_eq!(failed.error(), Some(&ParseError::Transport("truncated".into())));
    assert_eq!(r.finish(), Err(ParseError::Closed));
}

// ---------------------------------------------------------------------------
// Functions: dependencies
// ---------------------------------------------------------------------------

#[test]
fn after_references_only_earlier_sealed_sequences() {
    let click = r#"{"action":{"click":{"x":1,"y":2}}}"#;
    let mut p = FunctionsParser::new();
    assert!(seal(&mut p, 0, "a", "", click).is_ok());
    assert!(seal(&mut p, 1, "b", "", r#"{"action":{"speak":{"text":"hi"}}}"#).is_ok());
    let third = seal(&mut p, 2, "c", "", r#"{"after":[1,2],"action":"capture"}"#);
    assert!(third.is_ok(), "{:?}", third.error());
    assert_eq!(third.intents()[0].seq, 3);
    assert_eq!(
        third.intents()[0].kind,
        with_after(fx(Op::Capture, Target::None, None, None), &[1, 2])
    );

    let cases: &[(&str, ParseError)] = &[
        (r#"{"after":[2],"action":"capture"}"#, ParseError::DependencyForward(2)),
        (r#"{"after":[3],"action":"capture"}"#, ParseError::DependencyForward(3)),
        (r#"{"after":[9],"action":"capture"}"#, ParseError::DependencyForward(9)),
        (r#"{"after":[1,1],"action":"capture"}"#, ParseError::DependencyDuplicate(1)),
        (r#"{"after":[0],"action":"capture"}"#, ParseError::DependencyUnknown(0)),
    ];
    for (command, expected) in cases {
        assert_eq!(&second(command).unwrap_err(), expected, "{command}");
    }
    // The first command of a round can only depend on nothing.
    assert_eq!(
        first(r#"{"after":[1],"action":"capture"}"#),
        Err(ParseError::DependencyForward(1))
    );
    // Dependencies belong to effects only.
    assert!(is_unsupported(second(r#"{"after":[1],"tg":"+"}"#)));
    assert!(is_unsupported(second(r#"{"after":[1],"done":true}"#)));
    // An `after` that names a non-effect intent is valid: the executor
    // treats it as satisfied.
    for command in [
        r#"{"memory":"note"}"#,
        r#"{"wait":5}"#,
        r#"{"tg":"+"}"#,
        r#"{"renew":null}"#,
        r#"{"run":"A"}"#,
        r#"{"define":"T2","code":"A","steps":[]}"#,
        r#"{"emit":"T1","message":"x"}"#,
        r#"{"call":{"to":"P17"}}"#,
        r#"{"reply":{"ok":true}}"#,
        r#"{"edit":[{"Keep":1}]}"#,
        r#"{"sql":"SELECT 1"}"#,
        r#"{"program":"SELECT 1"}"#,
    ] {
        let mut p = FunctionsParser::new();
        assert!(seal(&mut p, 0, "a", "", command).is_ok(), "{command}");
        let step = seal(&mut p, 1, "b", "", r#"{"after":[1],"action":"capture"}"#);
        assert!(step.is_ok(), "{command}: {:?}", step.error());
        assert_eq!(
            step.intents()[0].kind,
            with_after(fx(Op::Capture, Target::None, None, None), &[1]),
            "{command}"
        );
    }
}

// ---------------------------------------------------------------------------
// Functions: limits
// ---------------------------------------------------------------------------

#[test]
fn the_round_holds_at_most_128_commands() {
    let click = r#"{"action":{"click":{"x":1,"y":2}}}"#;
    let mut p = FunctionsParser::new();
    for i in 0..MAX_INTENTS {
        let step = seal(&mut p, i as u64, &format!("c{i}"), "", click);
        assert!(step.is_ok(), "command {i}: {:?}", step.error());
        assert_eq!(step.intents()[0].seq, i as u64 + 1);
    }
    let over = seal(&mut p, 128, "c128", "", click);
    assert_eq!(over.error(), Some(&ParseError::TooMany));
    assert!(over.intents().is_empty());

    // An open call counts before it seals.
    let mut q = FunctionsParser::new();
    for i in 0..MAX_INTENTS {
        assert!(seal(&mut q, i as u64, &format!("c{i}"), "", click).is_ok());
    }
    assert_eq!(q.args_delta(128, "open", b"{").error(), Some(&ParseError::TooMany));

    // The completion marker is not a command.
    let mut r = FunctionsParser::new();
    for i in 0..MAX_INTENTS {
        assert!(seal(&mut r, i as u64, &format!("c{i}"), "", click).is_ok());
    }
    let end = r.feed(128, &Event::Completed { usage: None });
    assert!(end.is_ok());
    assert_eq!(end.intents()[0].kind, IntentKind::End);
    assert_eq!(r.finish(), Ok(()));
}

const SPEAK_SHELL: &str = r#"{"action":{"speak":{"text":""}}}"#;

fn sized_speak(total: usize) -> String {
    format!(
        r#"{{"action":{{"speak":{{"text":"{}"}}}}}}"#,
        "a".repeat(total - SPEAK_SHELL.len())
    )
}

#[test]
fn one_command_is_at_most_64_kib() {
    let exact = sized_speak(MAX_INTENT_BYTES);
    assert_eq!(exact.len(), MAX_INTENT_BYTES);
    match first(&exact) {
        Ok(IntentKind::Effect(Effect { op, target, text, count, after, resources, .. })) => {
            assert_eq!(op, Op::Speak);
            assert_eq!(target, Target::None);
            assert_eq!(text.map(|t| t.len()), Some(MAX_INTENT_BYTES - SPEAK_SHELL.len()));
            assert_eq!(count, None);
            assert!(after.is_empty());
            assert_eq!(resources, vec![Resource::Voice]);
        }
        other => panic!("an exact-size command must seal: {other:?}"),
    }
    let over = sized_speak(MAX_INTENT_BYTES + 1);
    assert_eq!(first(&over), Err(ParseError::TooLarge));

    // The limit applies while the arguments are still streaming.
    let mut p = FunctionsParser::new();
    let half = vec![b'a'; MAX_INTENT_BYTES / 2];
    assert!(p.args_delta(0, "c", &half).is_ok());
    assert!(p.args_delta(1, "c", &half).is_ok());
    assert_eq!(p.args_delta(2, "c", b"a").error(), Some(&ParseError::TooLarge));
}

// ---------------------------------------------------------------------------
// Functions: byte-wise chunking
// ---------------------------------------------------------------------------

fn functions_whole(calls: &[(&str, &[u8])]) -> (Vec<Intent>, Option<ParseError>) {
    let mut p = FunctionsParser::new();
    let mut intents = Vec::new();
    let mut seq = 0;
    for (id, bytes) in calls {
        let step = p.args_delta(seq, id, bytes);
        seq += 1;
        intents.extend(step.intents().iter().cloned());
        if let Some(e) = step.error() {
            return (intents, Some(e.clone()));
        }
    }
    for (id, _) in calls {
        let step = seal(&mut p, seq, id, "", "");
        seq += 1;
        intents.extend(step.intents().iter().cloned());
        if let Some(e) = step.error() {
            return (intents, Some(e.clone()));
        }
    }
    (intents, None)
}

fn functions_bytewise(calls: &[(&str, &[u8])]) -> (Vec<Intent>, Option<ParseError>) {
    let mut p = FunctionsParser::new();
    let mut intents = Vec::new();
    let mut seq = 0;
    for i in 0..calls.iter().map(|(_, b)| b.len()).max().unwrap_or(0) {
        for (id, bytes) in calls {
            if let Some(byte) = bytes.get(i) {
                let step = p.args_delta(seq, id, std::slice::from_ref(byte));
                seq += 1;
                intents.extend(step.intents().iter().cloned());
                if let Some(e) = step.error() {
                    return (intents, Some(e.clone()));
                }
            }
        }
    }
    for (id, _) in calls {
        let step = seal(&mut p, seq, id, "", "");
        seq += 1;
        intents.extend(step.intents().iter().cloned());
        if let Some(e) = step.error() {
            return (intents, Some(e.clone()));
        }
    }
    (intents, None)
}

#[test]
fn functions_bytewise_chunks_equal_the_whole_call() {
    let a = br#"{"action":{"click":{"x":1,"y":2}}}"#;
    let b = r#"{"action":{"speak":{"text":"你好，世界"}}}"#.as_bytes();
    let c = br#"{"after":[1],"action":"capture"}"#;
    // Escape sequences split across chunks decode once, at the seal.
    let d = br#"{"action":{"speak":{"text":"a\"b\\c\nd\u4f60e"}}}"#;
    let whole = functions_whole(&[("a", a), ("b", b), ("c", c), ("d", d)]);
    assert_eq!(whole.1, None);
    assert_eq!(whole.0.len(), 4);
    assert_eq!(
        whole.0[1].kind,
        fx(Op::Speak, Target::None, Some("你好，世界"), None)
    );
    assert_eq!(
        whole.0[2].kind,
        with_after(fx(Op::Capture, Target::None, None, None), &[1])
    );
    assert_eq!(
        whole.0[3].kind,
        fx(Op::Speak, Target::None, Some("a\"b\\c\nd你e"), None)
    );
    assert_eq!(functions_bytewise(&[("a", a), ("b", b), ("c", c), ("d", d)]), whole);

    // Interleaved calls keep their own arguments.
    let mut p = FunctionsParser::new();
    let mut seq = 0;
    for i in 0..a.len().max(b.len()) {
        if let Some(byte) = a.get(i) {
            assert!(p.args_delta(seq, "a", std::slice::from_ref(byte)).is_ok());
            seq += 1;
        }
        if let Some(byte) = b.get(i) {
            assert!(p.args_delta(seq, "b", std::slice::from_ref(byte)).is_ok());
            seq += 1;
        }
    }
    let first = seal(&mut p, seq, "a", "", "");
    let second = seal(&mut p, seq + 1, "b", "", "");
    assert_eq!(first.intents()[0].kind, whole.0[0].kind);
    assert_eq!(second.intents()[0].kind, whole.0[1].kind);

    // Malformed and oversized input fails the same way however it is chunked.
    let oversized = vec![b'{'; MAX_INTENT_BYTES + 1];
    let bad: &[(&str, &[u8])] = &[
        ("a", &br#"{"action":{"click":{"x":1,"y":2}}"#[..]),
        ("a", &br#"{"action":{"speak":{"text":"x"}"#[..]),
        ("a", &oversized[..]),
    ];
    for call in bad {
        let whole = functions_whole(std::slice::from_ref(call));
        let bytewise = functions_bytewise(std::slice::from_ref(call));
        assert!(whole.1.is_some(), "{call:?}");
        assert_eq!(bytewise, whole, "{call:?}");
    }
}

// ---------------------------------------------------------------------------
// Functions: strictness
// ---------------------------------------------------------------------------

#[test]
fn functions_reject_duplicate_fields_before_sealing_any_intent() {
    for (name, arguments) in [
        ("click", r#"{"x":1,"x":3,"y":4}"#),
        ("click", r#"{"x":1,"\u0078":3,"y":4}"#),
        ("click", r#"{"action":{"click":{"x":1,"y":2,"y":3}}}"#),
        ("click", r#"{"click":{"id":7},"click":{"id":9}}"#),
        ("click", r#"{"id":7,"resources":["voice"],"resources":["hid"]}"#),
        ("signal", r#"{"to":"T2","payload":{"items":[{"n":1,"n":2}]}}"#),
    ] {
        let mut parser = FunctionsParser::new();
        let result = seal(&mut parser, 0, "a", name, arguments);
        assert_eq!(result.error(), Some(&ParseError::Malformed), "{arguments}");
        assert!(result.intents().is_empty());
    }
    let mut parser = FunctionsParser::new();
    let repeated_in_siblings = r#"{"to":"T2","payload":[{"n":1},{"n":2}]}"#;
    let result = seal(&mut parser, 0, "b", "signal", repeated_in_siblings);
    assert!(result.is_ok(), "{:?}", result.error());
    assert_eq!(result.intents().len(), 1);
}

#[test]
fn malformed_commands_are_rejected() {
    let cases = [
        "[]",
        "{}",
        "null",
        r#"{"click":0}"#,
        r#"{"click":1.5}"#,
        r#"{"click":{"x":1}}"#,
        r#"{"click":{"x":1,"y":2,"z":3}}"#,
        r#"{"click":{"x":1.5,"y":2}}"#,
        r#"{"click":{"x":99999999999,"y":2}}"#,
        r#"{"click":3,"text":"x"}"#,
        r#"{"click":{"x":1,"y":2},"fill":3}"#,
        r#"{"click":{"x":1,"y":2},"nope":1}"#,
        r#"{"click":{"x":1,"y":2},"after":"1"}"#,
        r#"{"click":{"x":1,"y":2},"after":[1.5]}"#,
        r#"{"click":{"x":1,"y":2},"after":[-1]}"#,
        r#"{"speak":{}}"#,
        r#"{"speak":{"text":""}}"#,
        r#"{"speak":{"text":"hi","id":1}}"#,
        r#"{"fill":3}"#,
        r#"{"fill":{"id":3}}"#,
        r#"{"any":[1,1],"count":1}"#,
        r#"{"any":[1,2],"count":0}"#,
        r#"{"any":[1,2]}"#,
        r#"{"any":[],"count":1}"#,
        r#"{"any":[1,2],"count":1,"text":"x"}"#,
        r#"{"track":0}"#,
        r#"{"track":1,"method":"teleport"}"#,
        r#"{"wait":0}"#,
        r#"{"wait":3001}"#,
        r#"{"wait":true}"#,
        r#"{"look":false}"#,
        r#"{"done":1}"#,
        r#"{"capture":{"x":1}}"#,
        r#"{"tg":""}"#,
        r#"{"tg":"   "}"#,
        r#"{"tg":"+","afterMs":100}"#,
        r#"{"tg":{"cmd":"+","x":1}}"#,
        r#"{"run":""}"#,
        r#"{"run":"A B"}"#,
        r#"{"macro":{"id":"A","args":{}}}"#,
        r#"{"emit":"T1"}"#,
        r#"{"emit":"","message":"x"}"#,
        r#"{"signal":{"to":"T1","payload":"x","extra":1}}"#,
        r#"{"call":{}}"#,
        r#"{"sql":""}"#,
        r#"{"sql":{"query":"SELECT 1","args":1}}"#,
        r#"{"edit":[]}"#,
        r#"{"edit":[{"Keep":0}]}"#,
        r#"{"edit":[{"Keep":1.5}]}"#,
        r#"{"edit":[{"Keep":1,"Delete":2}]}"#,
        r#"{"edit":[{"Edit":[1]}]}"#,
        r#"{"edit":[{"Edit":[1,2]}]}"#,
        r#"{"edit":[{"keep":1}]}"#,
        r#"{"edit":{"Keep":1}}"#,
        r#"{"program":""}"#,
        r#"{"program":{"program":"x","id":1}}"#,
        r#"{"program":{"program":"x","function":""}}"#,
        r#"{"program":{"function":"f"}}"#,
        r#"{"text":1}"#,
        r#"{"text":{"text":"x"}}"#,
        r#"{"renew":true}"#,
        r#"{"renew":{"ms":1}}"#,
        r#"{"action":[]}"#,
        r#"{"action":{}}"#,
        r#"{"action":{"click":{"x":1,"y":2},"speak":{"text":"x"}}}"#,
        r#"{"action":{"speak":"hi"}}"#,
        r#"{"action":{"click":{"x":1,"y":2}},"look":true}"#,
        r#"{"define":"T2","code":"A"}"#,
        r#"{"define":"T2","code":"AB","steps":[]}"#,
        r#"{"define":"T2","code":"a","steps":[]}"#,
        r#"{"define":"T2","code":"A","steps":[{"click":0}]}"#,
        r#"{"define":{"target":"T2","code":"A","steps":[],"x":1}}"#,
        r#"{"reply":"ok","resources":["hid"]}"#,
        r#"{"hold_key":{}}"#,
        r#"{"hold_key":{"text":3}}"#,
        r#"{"hold_key":{"key":1}}"#,
        r#"{"hold_key":{"code":"Enter"}}"#,
        r#"{"hold_key":{"text":"a","key":"a"}}"#,
        r#"{"hold_button":{}}"#,
        r#"{"hold_button":{"text":"up"}}"#,
        r#"{"hold_button":{"button":"up"}}"#,
        r#"{"hold_button":{"button":1}}"#,
        r#"{"focus":{}}"#,
        r#"{"focus":{"window":1,"x":2}}"#,
        r#"{"focus":{"window":-1}}"#,
        r#"{"focus":{"window":1,"restore":1}}"#,
        r#"{"virtual_click":{"window":1,"x":1}}"#,
        r#"{"virtual_click":{"x":1,"y":2}}"#,
        r#"{"virtual_click":{"window":1,"x":1,"y":2,"restore":true}}"#,
        r#"{"click":{"x":1,"y":2,"restore":true}}"#,
        r#"{"click":{"x":1,"y":2},"window":1}"#,
        r#"{"speak":{"text":"x","restore":true}}"#,
        r#"{"move":{"x":1,"y":2,"restore":1}}"#,
        r#"{"move":{"id":1,"restore":true,"x":1}}"#,
        r#"{"action":{"click":{"id":3}}}"#,
        r#"{"action":{"click":{"x":1,"y":2,"id":3}}}"#,
        r#"{"action":{"hold_key":{"key":"Enter"}}}"#,
        r#"{"action":{"hold_key":{"text":"Enter"}}}"#,
        r#"{"action":{"hold_button":{"text":"left"}}}"#,
        r#"{"action":{"move":{"x":1,"y":2,"restore":true,"id":1}}}"#,
        r#"{"action":{"focus":{"window":7,"text":"x"}}}"#,
        r#"{"action":{"virtual_click":{"window":7,"x":1,"y":2,"restore":true}}}"#,
        r#"{"action":{"type":{"text":"x","id":1}}}"#,
        r#"{"action":{"speak":{"text":"x","restore":true}}}"#,
        r#"{"action":"capture","resources":["view"]}"#,
        r#"{"text":"x","resources":["hid"]}"#,
        r#"{"memory":"x","resources":["hid"]}"#,
        r#"{"action":{"click":{"x":1.0,"y":2}}}"#,
        r#"{"action":{"click":{"x":1e2,"y":2}}}"#,
        r#"{"action":{"move":{"x":-3.0,"y":4}}}"#,
        r#"{"action":{"focus":{"window":7.0}}}"#,
        r#"{"action":{"virtual_click":{"window":7,"x":1,"y":2.5}}}"#,
        r#"{"action":{"hold_key":{"code":3.0}}}"#,
        r#"{"after":[1.0],"action":"capture"}"#,
        r#"{"after":[4294967296],"action":"capture"}"#,
    ];
    for case in cases {
        assert_eq!(first(case), Err(ParseError::Malformed), "{case}");
    }
}

#[test]
fn explicit_resources_keep_only_the_extra_classes_for_the_kernel_lease() {
    use Resource::*;
    let effect = |arguments: &str| match first(arguments) {
        Ok(IntentKind::Effect(effect)) => effect,
        other => panic!("expected an effect for {arguments}: {other:?}"),
    };
    // Declaring only a required class adds no extra lease.
    let plain = effect(r#"{"click":{"x":1,"y":2}}"#);
    assert_eq!(plain.resources, vec![Hid]);
    assert!(plain.extra_resources.is_empty());
    let required = effect(r#"{"click":{"x":1,"y":2},"resources":["hid"]}"#);
    assert_eq!(required.resources, vec![Hid]);
    assert!(required.extra_resources.is_empty());
    // One explicitly added class is the only extra, and the merged list keeps
    // its historical required-first order.
    let voice = effect(r#"{"speak":{"text":"hi"},"resources":["voice","hud"]}"#);
    assert_eq!(voice.resources, vec![Voice, Hud]);
    assert_eq!(voice.extra_resources, vec![Hud]);
    let announce = effect(r#"{"announce":{"text":"hi"},"resources":["voice","hud"]}"#);
    assert_eq!(announce.resources, vec![Voice, Hud]);
    assert!(announce.extra_resources.is_empty());
    // Selector effects keep their declared extras too: their final click runs
    // inside the bound tool program.
    let any = effect(
        r#"{"any":{"ids":[1],"count":1},"resources":["view","voice","hid"]}"#,
    );
    assert_eq!(any.op, Op::Any);
    assert_eq!(any.resources, vec![Hid, View, Voice]);
    assert_eq!(any.extra_resources, vec![Voice]);
    let track = effect(r#"{"track":{"id":1},"resources":["hid","view","voice"]}"#);
    assert_eq!(track.op, Op::Track);
    assert_eq!(track.resources, vec![Hid, View, Voice]);
    assert_eq!(track.extra_resources, vec![Voice]);
    // Serialized intents stay unchanged when there is nothing extra; only an
    // explicit extra class adds the additive field.
    let json = serde_json::to_value(&plain).expect("an effect serializes");
    assert!(json.get("extra_resources").is_none(), "{json}");
    let json = serde_json::to_value(&voice).expect("an effect serializes");
    assert_eq!(json["extra_resources"], json!(["hud"]), "{json}");
}


#[test]
fn shapes_outside_the_vocabulary_are_unsupported() {
    let unsupported = [
        r#"{"define":"T2","code":"A","steps":[{"done":true}]}"#,
        r#"{"define":"T2","code":"A","steps":[{"define":"T3","code":"B","steps":[]}]}"#,
        r#"{"define":"T2","code":"A","steps":[{"run":"B"}]}"#,
        r#"{"define":"T2","code":"A","steps":[{"tg":"+"}]}"#,
        r#"{"define":"T2","code":"A","steps":[{"memory":"x"}]}"#,
        r#"{"define":"T2","code":"A","steps":[{"click":1,"resources":["hid"]}]}"#,
        r#"{"reply":"ok","after":[]}"#,
        r#"{"action":{"hold_key":{"code":3}}}"#,
        r#"{"hold_key":{"code":3}}"#,
        r#"{"text":"x","after":[1]}"#,
        r#"{"memory":"x","after":[2]}"#,
    ];
    for case in unsupported {
        assert!(is_unsupported(first(case)), "{case}");
    }
    // `after` is now part of the legacy step vocabulary (macro-deps T6): a
    // scalar click target id 1 is a valid step and its raw dependency list is
    // carried to the host translator, which validates the reference. Only
    // `resources` on a step stays a parser-level Unsupported shape above.
    assert!(first(r#"{"define":"T2","code":"A","steps":[{"click":1,"after":[1]}]}"#).is_ok());
    let malformed = [
        r#"{"action":"speak"}"#,
        r#"{"action":{"unknown":{}}}"#,
        r#"{"unknown":{"x":1}}"#,
    ];
    for case in malformed {
        assert_eq!(first(case), Err(ParseError::Malformed), "{case}");
    }
    // The unit variant's object form is the kernel's own.
    assert_eq!(
        first(r#"{"action":{"capture":null}}"#),
        Ok(fx(Op::Capture, Target::None, None, None))
    );
}

#[test]
fn flat_fill_does_not_depend_on_key_order() {
    let expected = fx(Op::Fill, Target::Object { id: 3 }, Some("hi"), None);
    for command in [r#"{"fill":3,"text":"hi"}"#, r#"{"text":"hi","fill":3}"#] {
        assert_eq!(first(command), Ok(expected.clone()), "{command}");
    }
}

#[test]
fn the_browser_shape_still_reads_javascript_numbers() {
    assert_eq!(
        first(r#"{"click":{"x":1.0,"y":2}}"#),
        Ok(fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None))
    );
    assert_eq!(
        first(r#"{"click":{"x":1e2,"y":2}}"#),
        Ok(fx(Op::Click, Target::Point { x: 100, y: 2 }, None, None))
    );
    assert_eq!(
        second(r#"{"after":[1.0],"look":true}"#),
        Ok(with_after(fx(Op::Capture, Target::None, None, None), &[1]))
    );
}

#[test]
fn declared_resources_may_add_classes_but_never_remove_them() {
    use Resource::*;
    let mut p = FunctionsParser::new();
    let declared = seal(
        &mut p,
        0,
        "a",
        "",
        r#"{"click":{"x":1,"y":2},"resources":["hid","view"]}"#,
    );
    assert_effect(
        &declared.intents()[0],
        1,
        Op::Click,
        Target::Point { x: 1, y: 2 },
        None,
        None,
        &[],
        &[Hid, View],
    );
    let virtual_click = seal(
        &mut p,
        1,
        "b",
        "",
        r#"{"click":{"x":1,"y":2},"resources":["virtual","hid"]}"#,
    );
    assert_eq!(
        virtual_click.intents()[0].kind,
        IntentKind::Effect(Effect {
            op: Op::Click,
            target: Target::Point { x: 1, y: 2 },
            text: None,
            count: None,
            window: None,
            restore: false,
            after: vec![],
            resources: vec![Hid, Virtual],
            extra_resources: vec![Virtual],
        })
    );
    assert_eq!(
        first(r#"{"virtual_click":{"window":1,"x":1,"y":2},"resources":["virtual","hid"]}"#),
        Ok(IntentKind::Effect(Effect {
            op: Op::VirtualClick,
            target: Target::Point { x: 1, y: 2 },
            text: None,
            count: None,
            window: Some(1),
            restore: false,
            after: vec![],
            resources: vec![Virtual, Hid],
            extra_resources: vec![Hid],
        }))
    );
    assert_eq!(
        first(r#"{"virtual_click":{"window":1,"x":1,"y":2},"resources":["hid"]}"#),
        Err(ParseError::Resource)
    );
    assert_eq!(
        first(r#"{"focus":{"window":1},"resources":["view"]}"#),
        Err(ParseError::Resource)
    );
    let announce = seal(
        &mut p,
        2,
        "c",
        "",
        r#"{"announce":{"text":"hi"},"resources":["hud","voice"]}"#,
    );
    assert_eq!(
        announce.intents()[0].kind,
        fx(Op::Announce, Target::None, Some("hi"), None)
    );
    for case in [
        r#"{"click":{"x":1,"y":2},"resources":["view"]}"#,
        r#"{"click":{"x":1,"y":2},"resources":[]}"#,
        r#"{"announce":{"text":"hi"},"resources":["voice"]}"#,
        r#"{"track":{"id":1},"resources":["hid"]}"#,
        r#"{"capture":null,"resources":["hid"]}"#,
    ] {
        assert_eq!(first(case), Err(ParseError::Resource), "{case}");
    }
    for case in [
        r#"{"click":{"x":1,"y":2},"resources":["hid","hid"]}"#,
        r#"{"click":{"x":1,"y":2},"resources":"hid"}"#,
        r#"{"click":{"x":1,"y":2},"resources":["pointer"]}"#,
        r#"{"tg":{"cmd":"+"},"resources":["hid"]}"#,
    ] {
        assert_eq!(first(case), Err(ParseError::Malformed), "{case}");
    }
}

#[test]
fn a_done_command_ends_the_round() {
    let mut p = FunctionsParser::new();
    let done = seal(&mut p, 0, "a", "", r#"{"done":true}"#);
    assert_eq!(done.intents()[0].kind, IntentKind::End);
    // Nothing follows the end marker, and the completion adds no second one.
    assert_eq!(
        seal(&mut p, 1, "b", "", r#"{"action":"capture"}"#).error(),
        Some(&ParseError::Closed)
    );
    assert!(p.feed(2, &Event::Completed { usage: None }).intents().is_empty());
}

// ---------------------------------------------------------------------------
// Compact
// ---------------------------------------------------------------------------

fn compact_chunks(chunks: &[&[u8]]) -> (Vec<Intent>, Option<ParseError>) {
    let mut p = CompactParser::new();
    let mut intents = Vec::new();
    for (seq, chunk) in chunks.iter().enumerate() {
        let step = p.delta(seq as u64, chunk);
        intents.extend(step.intents().iter().cloned());
        if let Some(e) = step.error() {
            return (intents, Some(e.clone()));
        }
    }
    (intents, None)
}

fn compact_whole(bytes: &[u8]) -> (Vec<Intent>, Option<ParseError>) {
    compact_chunks(&[bytes])
}

fn compact_bytewise(bytes: &[u8]) -> (Vec<Intent>, Option<ParseError>) {
    let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
    compact_chunks(&chunks)
}

#[test]
fn compact_emits_each_command_when_its_semicolon_arrives() {
    let mut p = CompactParser::new();
    let open = p.delta(0, b"C 1 2");
    assert!(open.is_ok() && open.intents().is_empty(), "no semicolon, no intent");
    let sealed = p.delta(1, b";");
    assert!(sealed.is_ok(), "{:?}", sealed.error());
    assert_eq!(sealed.intents().len(), 1, "the first command is out before later text");
    assert_effect(
        &sealed.intents()[0],
        1,
        Op::Click,
        Target::Point { x: 1, y: 2 },
        None,
        None,
        &[],
        &[Resource::Hid],
    );
    // The rest of the stream has not arrived yet.
    assert!(p.delta(2, b"S hi").intents().is_empty());
    let second = p.delta(3, b";");
    assert_eq!(second.intents().len(), 1);
    assert_eq!(
        second.intents()[0].kind,
        fx(Op::Speak, Target::None, Some("hi"), None)
    );
    assert_eq!(second.intents()[0].seq, 2);
}

#[test]
fn compact_table() {
    let table: &[(&str, IntentKind)] = &[
        ("C 1 2;", fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None)),
        ("C  -3   4 ;", fx(Op::Click, Target::Point { x: -3, y: 4 }, None, None)),
        ("C +5 -6;", fx(Op::Click, Target::Point { x: 5, y: -6 }, None, None)),
        ("S hi;", fx(Op::Speak, Target::None, Some("hi"), None)),
        ("S hello world;", fx(Op::Speak, Target::None, Some("hello world"), None)),
        ("S 你好，世界;", fx(Op::Speak, Target::None, Some("你好，世界"), None)),
        (
            "A 7;",
            IntentKind::Macro {
                id: "7".into(),
                args: vec![],
            },
        ),
        (
            "A 007;",
            IntentKind::Macro {
                id: "7".into(),
                args: vec![],
            },
        ),
        ("R;", IntentKind::Renew),
        (" R ;", IntentKind::Renew),
    ];
    for (text, expected) in table {
        let (intents, error) = compact_whole(text.as_bytes());
        assert_eq!(error, None, "{text}");
        assert_eq!(intents.len(), 1, "{text}");
        assert_eq!(intents[0].seq, 1, "{text}");
        assert_eq!(&intents[0].kind, expected, "{text}");
    }

    let (intents, error) = compact_whole(b"C 1 2;S hi;");
    assert_eq!(error, None);
    assert_eq!(intents.len(), 2);
    assert_eq!(intents[0].seq, 1);
    assert_eq!(intents[1].seq, 2);
    assert_eq!(
        intents[0].kind,
        fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None)
    );
    assert_eq!(
        intents[1].kind,
        fx(Op::Speak, Target::None, Some("hi"), None)
    );

    let (intents, error) = compact_whole(b"C 1 2;S hi;A 3;R;C 5 6;");
    assert_eq!(error, None);
    let kinds: Vec<&IntentKind> = intents.iter().map(|i| &i.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None),
            &fx(Op::Speak, Target::None, Some("hi"), None),
            &IntentKind::Macro {
                id: "3".into(),
                args: vec![]
            },
            &IntentKind::Renew,
            &fx(Op::Click, Target::Point { x: 5, y: 6 }, None, None),
        ]
    );
    assert_eq!(
        intents.iter().map(|i| i.seq).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
}

#[test]
fn compact_malformed_input_stops_the_parser() {
    let cases: &[&[u8]] = &[
        b"C 1;",
        b"C 1 2 3;",
        b"C x y;",
        b"C 1 2.5;",
        b"C;",
        b"C 99999999999 2;",
        b"S;",
        b"S ;",
        b"S  ;",
        b"A;",
        b"A x;",
        b"A  7;",
        b"A -1;",
        b"A 4294967296;",
        b"X 1;",
        b"D 100;",
        b"1 2;",
        b";;",
        b" R R;",
        b"{\"click\":1};",
        b"\xff\xfe;",
    ];
    for case in cases {
        let (intents, error) = compact_whole(case);
        assert_eq!(intents.len(), 0, "{case:?}");
        assert_eq!(error, Some(ParseError::Malformed), "{case:?}");
    }
    assert_eq!(compact_whole(b"C 1 2;;").0.len(), 1);
    // Commands sealed before the error stay intents.
    let (intents, error) = compact_whole(b"C 1 2;S hi;Q;");
    assert_eq!(intents.len(), 2);
    assert_eq!(error, Some(ParseError::Malformed));
    // A failed parser stays closed.
    let mut p = CompactParser::new();
    assert_eq!(p.delta(0, b"Q;").error(), Some(&ParseError::Malformed));
    let after = p.delta(1, b"C 1 2;");
    assert!(after.intents().is_empty());
    assert_eq!(after.error(), Some(&ParseError::Closed));
}

#[test]
fn compact_limits() {
    let many = "C 1 2;".repeat(MAX_INTENTS);
    let (intents, error) = compact_whole(many.as_bytes());
    assert_eq!(error, None);
    assert_eq!(intents.len(), MAX_INTENTS);
    let over = "C 1 2;".repeat(MAX_INTENTS + 1);
    let (intents, error) = compact_whole(over.as_bytes());
    assert_eq!(intents.len(), MAX_INTENTS);
    assert_eq!(error, Some(ParseError::TooMany));

    let exact = format!("S {};", "a".repeat(MAX_INTENT_BYTES - 2));
    let (intents, error) = compact_whole(exact.as_bytes());
    assert_eq!(error, None);
    assert_eq!(intents.len(), 1);
    let over = format!("S {};", "a".repeat(MAX_INTENT_BYTES - 1));
    let (_, error) = compact_whole(over.as_bytes());
    assert_eq!(error, Some(ParseError::TooLarge));
}

#[test]
fn compact_bytewise_chunks_equal_the_whole_text() {
    let streams: &[&[u8]] = &[
        b"C 1 2;S hi;",
        b"C 1 2;S hi;A 3;R;C 5 6;",
        "C 1 2;S 你好，世界;".as_bytes(),
        b"C 1 2;S hi;Q;",
        b"C 1;",
        b"S  ;",
    ];
    for stream in streams {
        let whole = compact_whole(stream);
        let bytewise = compact_bytewise(stream);
        assert_eq!(bytewise, whole, "{stream:?}");
        assert_eq!(compact_chunks(&[&stream[..3], &stream[3..]]), whole, "{stream:?}");
    }
    // The first command is sealed long before the byte of the second one.
    let mut p = CompactParser::new();
    let stream = b"C 1 2;S hi;";
    let mut emitted_at = None;
    for (i, byte) in stream.iter().enumerate() {
        let step = p.delta(i as u64, std::slice::from_ref(byte));
        if !step.intents().is_empty() {
            emitted_at = Some(i);
            break;
        }
    }
    assert_eq!(emitted_at, Some(5), "the first command is out at its semicolon");
}

#[test]
fn compact_reads_only_output_text_and_needs_a_completion() {
    let mut p = CompactParser::new();
    assert!(
        p.feed(0, &Event::ReasoningDelta("C 9 9;".into()))
            .intents()
            .is_empty()
    );
    assert!(
        p.feed(1, &Event::ItemAdded(json!({"type": "message"})))
            .intents()
            .is_empty()
    );
    assert!(
        p.feed(2, &item_done(json!({"type": "message", "content": []})))
            .intents()
            .is_empty()
    );
    let tool = p.feed(
        3,
        &Event::ItemAdded(json!({"type": "function_call", "name": "tg"})),
    );
    assert_eq!(tool.error(), Some(&ParseError::UnexpectedEvent));

    let mut q = CompactParser::new();
    let text = q.feed(0, &Event::TextDelta("C 1 2;".into()));
    assert_eq!(text.intents().len(), 1);
    // A repeated or older transport sequence is not replayed.
    assert!(q.feed(0, &Event::TextDelta("C 1 2;".into())).intents().is_empty());
    assert!(q.feed(0, &Event::TextDelta("S hi;".into())).intents().is_empty());
    assert_eq!(q.feed(1, &Event::TextDelta("S hi;".into())).intents().len(), 1);
    let end = q.feed(2, &Event::Completed { usage: None });
    assert_eq!(end.intents()[0].kind, IntentKind::End);
    assert_eq!(end.intents()[0].seq, 3);
    assert_eq!(q.finish(), Ok(()));

    // Unsealed text, or no completion event, leaves the stream incomplete.
    let mut r = CompactParser::new();
    assert!(r.delta(0, b"C 1 2;S hi").is_ok());
    assert_eq!(r.finish(), Err(ParseError::Incomplete));
    let mut s = CompactParser::new();
    assert!(s.delta(0, b"C 1 2;  \n").is_ok());
    assert_eq!(s.finish(), Err(ParseError::Incomplete));
    assert!(s.feed(1, &Event::Completed { usage: None }).is_ok());
    assert_eq!(s.finish(), Ok(()));
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

fn bindings() -> Vec<(char, IntentKind)> {
    vec![
        (
            '1',
            fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None),
        ),
        (
            '2',
            fx(Op::Speak, Target::None, Some("hello"), None),
        ),
        ('w', IntentKind::Wait),
        (
            '7',
            IntentKind::Macro {
                id: "7".into(),
                args: vec![],
            },
        ),
    ]
}

fn symbols_chunks(chunks: &[&[u8]]) -> (Vec<Intent>, Option<ParseError>) {
    let mut p = SymbolsParser::new(bindings()).unwrap();
    let mut intents = Vec::new();
    for (seq, chunk) in chunks.iter().enumerate() {
        let step = p.delta(seq as u64, chunk);
        intents.extend(step.intents().iter().cloned());
        if let Some(e) = step.error() {
            return (intents, Some(e.clone()));
        }
    }
    (intents, None)
}

#[test]
fn symbols_emit_one_intent_per_character() {
    let mut p = SymbolsParser::new(bindings()).unwrap();
    let click = p.delta(0, b"1");
    assert_eq!(click.intents().len(), 1);
    assert_eq!(click.intents()[0].seq, 1);
    assert_eq!(
        click.intents()[0].kind,
        fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None)
    );
    let speak = p.delta(1, b"2");
    assert_eq!(speak.intents().len(), 1);
    assert_eq!(speak.intents()[0].seq, 2);
    // A repeated character is a repeated action.
    let again = p.delta(2, b"1");
    assert_eq!(again.intents().len(), 1);
    assert_eq!(again.intents()[0].seq, 3);
    // Several characters in one push each produce their own intent.
    let batch = p.delta(3, b"7w2");
    assert_eq!(batch.intents().len(), 3);
    assert_eq!(
        batch.intents().iter().map(|i| i.seq).collect::<Vec<_>>(),
        vec![4, 5, 6]
    );
    assert_eq!(
        batch.intents()[0].kind,
        IntentKind::Macro {
            id: "7".into(),
            args: vec![]
        }
    );
    assert_eq!(batch.intents()[1].kind, IntentKind::Wait);
    // A repeated or older transport sequence is not replayed.
    assert!(p.delta(3, b"1").intents().is_empty());
    assert!(p.delta(2, b"1").intents().is_empty());
}

#[test]
fn symbols_plus_is_only_valid_at_the_end() {
    let (intents, error) = symbols_chunks(&[b"12+"]);
    assert_eq!(error, None);
    assert_eq!(
        intents.iter().map(|i| &i.kind).collect::<Vec<_>>(),
        vec![
            &fx(Op::Click, Target::Point { x: 1, y: 2 }, None, None),
            &fx(Op::Speak, Target::None, Some("hello"), None),
            &IntentKind::Renew,
        ]
    );
    assert_eq!(intents[2].seq, 3);

    for stream in [&b"1+2"[..], b"1++", b"+1", b"1+ "] {
        let (intents, error) = symbols_chunks(&[stream]);
        assert_eq!(error, Some(ParseError::Symbol), "{stream:?}");
        assert!(
            intents.len() <= 2 && !intents.iter().any(|i| i.seq > 2),
            "{stream:?}: nothing is emitted after the renewal"
        );
    }
    // After the renewal the stream may only complete.
    let mut p = SymbolsParser::new(bindings()).unwrap();
    assert_eq!(p.delta(0, b"1+").intents().len(), 2);
    let end = p.feed(1, &Event::Completed { usage: None });
    assert_eq!(end.intents()[0].kind, IntentKind::End);
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn symbols_reject_unbound_and_illegal_characters() {
    for stream in [&b"1 2"[..], b"1?", b"[1,2]", "🦊".as_bytes(), b"3", b"1\n", b"\xc3"] {
        let (intents, error) = symbols_chunks(&[stream]);
        assert_eq!(error, Some(ParseError::Symbol), "{stream:?}");
        // Whatever was sealed before the illegal character stays an intent.
        assert!(intents.iter().all(|i| i.seq <= 1), "{stream:?}");
    }
    for table in [
        vec![('+', IntentKind::Wait)],
        vec![('-', IntentKind::Wait)],
        vec![('é', IntentKind::Wait)],
        vec![('1', IntentKind::Wait), ('1', IntentKind::End)],
    ] {
        assert_eq!(SymbolsParser::new(table).err(), Some(ParseError::Symbol));
    }
    let mut p = SymbolsParser::new(bindings()).unwrap();
    assert_eq!(p.delta(0, b"3").error(), Some(&ParseError::Symbol));
    let after = p.delta(1, b"1");
    assert!(after.intents().is_empty());
    assert_eq!(after.error(), Some(&ParseError::Closed));
}

#[test]
fn symbols_hold_at_most_128_intents() {
    let (intents, error) = symbols_chunks(&[&b"1".repeat(MAX_INTENTS)]);
    assert_eq!(error, None);
    assert_eq!(intents.len(), MAX_INTENTS);
    assert_eq!(intents[MAX_INTENTS - 1].seq, MAX_INTENTS as u64);
    let (intents, error) = symbols_chunks(&[&b"1".repeat(MAX_INTENTS + 1)]);
    assert_eq!(intents.len(), MAX_INTENTS);
    assert_eq!(error, Some(ParseError::TooMany));
    // The completion marker is not a command.
    let mut p = SymbolsParser::new(bindings()).unwrap();
    assert!(p.delta(0, &b"1".repeat(MAX_INTENTS)).is_ok());
    let end = p.feed(1, &Event::Completed { usage: None });
    assert_eq!(end.intents()[0].kind, IntentKind::End);
    assert_eq!(p.finish(), Ok(()));
}

#[test]
fn symbols_bytewise_chunks_equal_the_whole_push() {
    for stream in [&b"12"[..], b"1123+", b"1+2", b"1?", b"127w"] {
        let whole = symbols_chunks(&[stream]);
        let chunks: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(symbols_chunks(&chunks), whole, "{stream:?}");
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

#[test]
fn the_parser_follows_the_round_protocol() {
    let mut functions = Parser::new(Protocol::Functions);
    assert_eq!(functions.protocol(), Protocol::Functions);
    let step = functions.feed(
        0,
        &Event::FunctionArgsDone {
            call_id: "c".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"+"}"#.into(),
        },
    );
    assert_eq!(step.intents()[0].kind, IntentKind::Manage { tg: "+".into() });
    // Output text is not a tool call.
    assert!(
        functions
            .feed(1, &Event::TextDelta("C 1 2;".into()))
            .intents()
            .is_empty()
    );
    assert!(functions.feed(2, &Event::Completed { usage: None }).is_ok());
    assert_eq!(functions.finish(), Ok(()));

    let mut compact = Parser::new(Protocol::Compact);
    assert_eq!(compact.protocol(), Protocol::Compact);
    // A tool call is not compact text.
    let tool = compact.feed(
        0,
        &Event::FunctionArgsDone {
            call_id: "c".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"+"}"#.into(),
        },
    );
    assert_eq!(tool.error(), Some(&ParseError::UnexpectedEvent));

    let mut symbols = Parser::symbols(bindings()).unwrap();
    assert_eq!(symbols.protocol(), Protocol::Symbols);
    let step = symbols.feed(0, &Event::TextDelta("12+".into()));
    assert_eq!(step.intents().len(), 3);
    assert!(symbols.feed(1, &Event::Completed { usage: None }).is_ok());
    assert_eq!(symbols.finish(), Ok(()));
    assert_eq!(
        Parser::symbols([('+', IntentKind::Wait)]).err(),
        Some(ParseError::Symbol)
    );
}

#[test]
fn multi_select_count_is_refused_before_execution() {
    // First deliverable promise: one call clicks exactly one member. The
    // parser, menu and executor all refuse count != 1; a larger count must
    // never become an unconstrained or partially executed multi-click.
    for command in [
        r#"{"any":[1,2],"count":2}"#,
        r#"{"any":[1,2],"count":3}"#,
        r#"{"any":{"ids":[1,2],"count":2}}"#,
        r#"{"any":{"ids":[1,2],"count":3}}"#,
        r#"{"any":[1],"count":2}"#,
    ] {
        assert_eq!(
            first(command),
            Err(ParseError::Unsupported(
                "any clicks exactly one member; count must be 1 and multi-select is not supported"
            )),
            "{command}"
        );
    }
    // A task field is not part of the model vocabulary: it cannot be passed
    // through the command shape, so model text cannot pick a host task key.
    assert_eq!(
        first(r#"{"any":[1,2],"count":1,"task":"shared"}"#),
        Err(ParseError::Malformed)
    );
    // Positive control: the same shapes with count=1 parse as one Any intent.
    for command in [
        r#"{"any":[1,2],"count":1}"#,
        r#"{"any":{"ids":[1,2],"count":1}}"#,
        r#"{"any":[1],"count":1}"#,
    ] {
        let kind = first(command).unwrap_or_else(|error| panic!("{command}: {error:?}"));
        let IntentKind::Effect(effect) = kind else {
            panic!("{command}: not an effect");
        };
        assert_eq!(effect.op, Op::Any, "{command}");
        assert_eq!(effect.count, Some(1), "{command}");
    }
}

#[test]
fn model_menu_ids_limit_is_128_and_matches_the_parser_boundary() {
    // Review B2: the model-facing schema, parser and PROTOCOLS.md must agree.
    // 128 is the model-entry limit; the host tool payload selector has its
    // own separate 256-entry limit and is not advertised to the model.
    let tools = hyperreactor_kernel::host::assembly::core_tools();
    let any = tools
        .iter()
        .find(|tool| tool["name"] == "any")
        .expect("the any schema is installed");
    assert_eq!(
        any["parameters"]["properties"]["ids"]["maxItems"],
        serde_json::json!(128),
        "model menu ids.maxItems: {any}"
    );
    assert!(
        any["parameters"]["properties"]["ids"]["description"]
            .as_str()
            .unwrap()
            .contains("at most 128"),
        "{any}"
    );
    assert_eq!(
        any["parameters"]["properties"]["count"]["maximum"],
        serde_json::json!(1),
        "{any}"
    );

    let ids128: Vec<u64> = (1..=128).collect();
    for command in [
        serde_json::json!({"any":{"ids":ids128,"count":1}}).to_string(),
        serde_json::json!({"any":ids128,"count":1}).to_string(),
    ] {
        let parsed = first(&command).unwrap_or_else(|error| panic!("128 ids must parse: {error:?}"));
        let IntentKind::Effect(effect) = parsed else {
            panic!("not an effect");
        };
        assert_eq!(effect.op, Op::Any);
        assert_eq!(effect.count, Some(1));
        match effect.target {
            Target::Set { ids } => assert_eq!(ids.len(), 128),
            other => panic!("unexpected target {other:?}"),
        }
    }

    let ids129: Vec<u64> = (1..=129).collect();
    for command in [
        serde_json::json!({"any":{"ids":ids129,"count":1}}).to_string(),
        serde_json::json!({"any":ids129,"count":1}).to_string(),
    ] {
        assert_eq!(
            first(&command),
            Err(ParseError::Malformed),
            "129 ids is beyond the advertised model limit"
        );
    }
}
