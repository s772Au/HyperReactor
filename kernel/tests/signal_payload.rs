//! Signals carry an optional payload and the sender the kernel authenticated.
//! A signal without a payload starts the round it always started.
use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring, Turn,
    contract::{
        TriggerConfig,
        config::{SignalSpec, SourceKind},
    },
    timing::Window,
    tools::{Error, Status},
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn caller_trigger() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    }
}
fn signal_instance(name: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: name.to_string(),
    });
    c
}

/// A caller, one instance that takes handle-addressed signals and two that
/// subscribe to the name `ping`.
struct World {
    k: Kernel,
    caller: Handle,
    star: Handle,
    a: Handle,
    b: Handle,
}
impl World {
    fn new() -> Self {
        let mut k = Kernel::new(6);
        let caller = k.register_trigger(0, Rights::ALL, caller_trigger()).unwrap();
        let mut register = |slot: usize, name: &str| {
            k.register_config(
                slot,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(signal_instance(name)),
                0,
            )
            .unwrap()
        };
        // `*` takes the handle-addressed form, and every named signal too.
        let star = register(1, "*");
        let a = register(2, "ping");
        let b = register(3, "ping");
        World {
            k,
            caller,
            star,
            a,
            b,
        }
    }
    fn caller_turn(&mut self, now: u64) -> Turn {
        self.k
            .trigger(self.caller, Event::External, now, || true)
            .expect("the caller's round starts")
    }
}

#[test]
fn a_signal_round_reads_its_payload_and_its_sender() {
    let mut w = World::new();
    let caller_turn = w.caller_turn(1);
    // Without a payload nothing changes: no message, no sender handle; the
    // caller the kernel recorded is still there.
    let plain = w
        .k
        .signal(&caller_turn, w.star, 2, |_, _| true, || true)
        .unwrap();
    assert_eq!(plain.signal_payload(), None);
    assert_eq!(plain.arguments(), None);
    assert_eq!(plain.sender(), None);
    assert_eq!(plain.caller(), Some(w.caller));
    assert_eq!(plain.source(), w.star);
    w.k.fail(plain);
    // With one: the round reads it, and the sender the kernel authenticated.
    let payload = json!({"text": "hello", "n": 1, "items": [1, 2, 3]});
    let mut child = w
        .k
        .signal_with(
            &caller_turn,
            w.star,
            payload.clone(),
            3,
            |_, _| true,
            || true,
        )
        .unwrap()
        .expect("the signal is delivered");
    assert_eq!(child.signal_payload(), Some(&payload));
    assert_eq!(child.arguments(), Some(&payload));
    assert_eq!(child.sender(), Some(w.caller));
    assert_eq!(child.caller(), Some(w.caller));
    assert_eq!(child.source(), w.star);
    // A signal has no reply channel, and the round is an ordinary round: it
    // ends like any other.
    assert!(!w.k.reply(&mut child, json!(1)));
    w.k.fail(child);
    assert_eq!(w.k.state(w.star).expect("state").inflight(), 0);
    // `null` and `None` are no payload.
    let none = w
        .k
        .signal_with(&caller_turn, w.star, Value::Null, 4, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    assert_eq!(none.signal_payload(), None);
    w.k.fail(none);
    let none = w
        .k
        .signal_with(
            &caller_turn,
            w.star,
            None::<Value>,
            5,
            |_, _| true,
            || true,
        )
        .unwrap()
        .expect("the signal is delivered");
    assert_eq!(none.signal_payload(), None);
    w.k.fail(none);
    w.k.fail(caller_turn);
}

#[test]
fn a_payload_decides_nothing() {
    let mut w = World::new();
    // The callee may fire and run, and holds no HID.
    let weak = w
        .k
        .register_config(
            4,
            Ring::Reactor,
            Rights::FIRE | Rights::RUN,
            Arc::new(signal_instance("*")),
            0,
        )
        .unwrap();
    let caller_turn = w.caller_turn(1);
    let payload = json!({
        "caller": "T9", "from": "T9", "source": "T9",
        "rights": "all", "hid": true, "grant": true,
    });
    let child = w
        .k
        .signal_with(&caller_turn, weak, payload, 2, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    // The sender is the one the kernel authenticated, whatever the payload says.
    assert_eq!(child.caller(), Some(w.caller));
    assert_eq!(child.sender(), Some(w.caller));
    assert_eq!(child.source(), weak);
    // And no right came with it: its click is refused at dispatch.
    assert!(!w.k.permits(weak, Rights::HID));
    let s = w.k.open_stream(child, 2).unwrap();
    w.k.tool_chunk(
        s,
        1,
        r#"{"action":{"click":{"x":1,"y":2}}}"#.as_bytes(),
        true,
        2,
    )
    .unwrap();
    assert!(w.k.next_job(2).unwrap().is_none());
    assert_eq!(w.k.status(s, 1), Some(Status::Denied));
    w.k.close_stream(s, 3).unwrap();
    let turn = w
        .k
        .collect_stream(s, &mut Window::new(1))
        .unwrap()
        .expect("the turn comes back");
    w.k.fail(turn);
    w.k.fail(caller_turn);
}

#[test]
fn an_oversized_payload_is_refused_before_any_round() {
    let mut w = World::new();
    let caller_turn = w.caller_turn(1);
    let before = w.k.state(w.star).expect("state").fires();
    let long_string = json!({"text": "x".repeat(70_000)});
    let long_total = Value::Array(vec![json!("x"); 80_000]);
    let deep = (0..20).fold(json!(1), |value, _| json!([value]));
    // The outermost container is the first level: 17 levels are one too many.
    let too_deep = (0..17).fold(json!(1), |value, _| json!([value]));
    for payload in [long_string, long_total, deep, too_deep] {
        assert!(matches!(
            w.k
                .signal_with(&caller_turn, w.star, payload.clone(), 2, |_, _| true, || true),
            Err(Error::Limit)
        ));
        assert!(matches!(
            w.k.signal_named_with(&caller_turn, "ping", payload.clone(), 2, |_, _| true, || true),
            Err(Error::Limit)
        ));
        assert!(matches!(
            w.k.deliver_with(Event::Signal { name: "ping".into() }, payload, 2, |_| true),
            Err(Error::Limit)
        ));
    }
    // No round started anywhere.
    for h in [w.star, w.a, w.b] {
        let state = w.k.state(h).expect("state");
        assert_eq!(state.fires(), before);
        assert_eq!(state.inflight(), 0);
    }
    // What the limits allow goes through: 60 KiB of text, 16 levels.
    let text = json!({"text": "x".repeat(60_000)});
    let round = w
        .k
        .signal_with(&caller_turn, w.star, text, 3, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    w.k.fail(round);
    let deep = (0..16).fold(json!(1), |value, _| json!([value]));
    let round = w
        .k
        .signal_with(&caller_turn, w.star, deep, 4, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    w.k.fail(round);
    w.k.fail(caller_turn);
}

#[test]
fn named_and_broadcast_signals_carry_the_payload() {
    let mut w = World::new();
    let caller_turn = w.caller_turn(1);
    let payload = json!({"text": "hi"});
    // Named: every subscriber reads the payload and the sender.
    let turns = w
        .k
        .signal_named_with(
            &caller_turn,
            "ping",
            payload.clone(),
            2,
            |_, _| true,
            || true,
        )
        .unwrap();
    assert_eq!(turns.len(), 3);
    for turn in &turns {
        assert_eq!(turn.signal_payload(), Some(&payload));
        assert_eq!(turn.sender(), Some(w.caller));
        assert_eq!(turn.caller(), Some(w.caller));
    }
    for turn in turns {
        w.k.fail(turn);
    }
    // Without a payload: the rounds are what they were.
    let turns = w.k.signal_named(&caller_turn, "ping", 3, |_, _| true, || true);
    assert_eq!(turns.len(), 3);
    for turn in &turns {
        assert_eq!(turn.signal_payload(), None);
        assert_eq!(turn.sender(), None);
        assert_eq!(turn.caller(), Some(w.caller));
    }
    for turn in turns {
        w.k.fail(turn);
    }
    // Broadcast by the host: the payload is there, and there is no sender.
    let turns = w
        .k
        .deliver_with(
            Event::Signal {
                name: "ping".into(),
            },
            payload.clone(),
            4,
            |_| true,
        )
        .unwrap();
    assert_eq!(turns.len(), 3);
    for turn in &turns {
        assert_eq!(turn.signal_payload(), Some(&payload));
        assert_eq!(turn.sender(), None);
        assert_eq!(turn.caller(), None);
    }
    for turn in turns {
        w.k.fail(turn);
    }
    let turns = w.k.deliver(
        Event::Signal {
            name: "ping".into(),
        },
        5,
        |_| true,
    );
    assert_eq!(turns.len(), 3);
    for turn in &turns {
        assert_eq!(turn.signal_payload(), None);
    }
    for turn in turns {
        w.k.fail(turn);
    }
    w.k.fail(caller_turn);
}

#[test]
fn a_twin_carries_no_payload() {
    let mut w = World::new();
    let caller_turn = w.caller_turn(1);
    let child = w
        .k
        .signal_with(
            &caller_turn,
            w.star,
            json!({"text": "hi"}),
            2,
            |_, _| true,
            || true,
        )
        .unwrap()
        .expect("the signal is delivered");
    // A twin is a second handle to the round, not a copy of its message.
    let twin = child.twin();
    assert_eq!(twin.signal_payload(), None);
    assert_eq!(twin.arguments(), None);
    assert_eq!(twin.sender(), None);
    assert_eq!(twin.caller(), Some(w.caller));
    // Given back in place of a lost turn, the round has no payload any more.
    let s = w.k.open_stream(child, 2).unwrap();
    let taken = w.k.take_stream_turn(s).unwrap();
    let spare = taken.twin();
    drop(taken);
    w.k.restore_stream_turn(s, spare).unwrap();
    w.k.close_stream(s, 3).unwrap();
    let turn = w
        .k
        .collect_stream(s, &mut Window::new(1))
        .unwrap()
        .expect("the turn comes back");
    assert_eq!(turn.signal_payload(), None);
    w.k.fail(turn);
    w.k.fail(caller_turn);
}