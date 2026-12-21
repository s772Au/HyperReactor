//! `source.call_only`: a signal endpoint that takes handle-addressed calls
//! only. A named broadcast skips it while it is still matching, so nothing is
//! charged for it.
use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring,
    admission::Limits,
    contract::{
        Status, TriggerConfig,
        config::{ConditionSpec, ExternalSpec, SignalSpec, SourceKind},
    },
    signals::Poll,
    triggers::{Event, RegisterError, Source, Target, Trigger},
};
use serde_json::json;
use std::sync::Arc;

fn kernel() -> Kernel {
    Kernel::with_limits(
        8,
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
/// A model Trigger woken by a signal of this name.
fn signal_instance(name: &str, call_only: Option<bool>) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: name.to_string(),
    });
    c.source.call_only = call_only;
    c
}
fn caller() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    }
}
fn register(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .expect("the instance registers")
}
fn rules(error: RegisterError) -> Vec<&'static str> {
    match error {
        RegisterError::Invalid(violations) => violations.into_iter().map(|v| v.rule).collect(),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_named_broadcast_never_reaches_a_call_only_endpoint() {
    let mut k = kernel();
    let from = k.register_trigger(0, Rights::ALL, caller()).unwrap();
    let tool = register(&mut k, 1, signal_instance("*", Some(true)));
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    let instances = k.live_instances();
    let charged = k.admission_charges();
    k.drain_events();
    // Named, from a turn and broadcast by the host, with and without a
    // payload: nothing reaches the endpoint.
    assert!(
        k.signal_named(&caller_turn, "ping", 2, |_, _| true, || true)
            .is_empty()
    );
    assert!(
        k.signal_named(&caller_turn, "*", 2, |_, _| true, || true)
            .is_empty()
    );
    assert!(
        k.deliver(
            Event::Signal {
                name: "ping".into()
            },
            2,
            |_| true
        )
        .is_empty()
    );
    assert!(
        k.deliver_with(
            Event::Signal {
                name: "*".into()
            },
            json!({"text": "x"}),
            2,
            |_| true
        )
        .unwrap()
        .is_empty()
    );
    // Nothing was charged: no fire, no round, no quota, no event, and the
    // instance is what it was.
    let state = k.state(tool).expect("state");
    assert_eq!(state.fires(), 0);
    assert_eq!(state.inflight(), 0);
    assert_eq!(state.status(), Status::Running);
    assert_eq!(k.admission_charges(), charged, "no round was charged");
    assert!(k.drain_events().is_empty());
    assert_eq!(k.live_instances(), instances);
    // The handle-addressed call still arrives, with its reply channel.
    let (mut child, reply) = k
        .call(
            &caller_turn,
            tool,
            json!({"x": 1}),
            3,
            |_, _| true,
            || true,
        )
        .expect("the call is delivered");
    assert_eq!(child.caller(), Some(from));
    assert_eq!(child.source(), tool);
    assert_eq!(k.admission_charges(), (charged.0 + 1, 0), "the call is one round");
    assert!(k.reply(&mut child, json!(42)));
    assert_eq!(reply.poll(&k, &caller_turn), Poll::Returned(json!(42)));
    k.fail(child);
    k.fail(caller_turn);
}

#[test]
fn the_default_and_null_keep_the_broadcast() {
    let mut k = kernel();
    let from = k.register_trigger(0, Rights::ALL, caller()).unwrap();
    let absent = register(&mut k, 1, signal_instance("ping", None));
    let explicit = register(&mut k, 2, signal_instance("ping", Some(false)));
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    let charged = k.admission_charges();
    let turns = k.signal_named(&caller_turn, "ping", 2, |_, _| true, || true);
    assert_eq!(turns.len(), 2);
    for h in [absent, explicit] {
        let state = k.state(h).expect("state");
        assert_eq!(state.fires(), 1);
        assert_eq!(state.inflight(), 1);
    }
    assert_eq!(k.admission_charges(), (charged.0 + 2, 0));
    for turn in turns {
        k.fail(turn);
    }
    k.fail(caller_turn);
    // Through JSON: a source without the key and one with `null` both read as
    // `false`.
    let mut without = serde_json::to_value(signal_instance("ping", None)).unwrap();
    without["source"]
        .as_object_mut()
        .expect("an object")
        .remove("call_only");
    let mut null = serde_json::to_value(signal_instance("ping", None)).unwrap();
    null["source"]["call_only"] = json!(null);
    for value in [without, null] {
        let config: TriggerConfig = serde_json::from_value(value).expect("the configuration");
        assert!(!config.source.is_call_only());
        assert_eq!(config.source.call_only, None);
    }
}

#[test]
fn a_broadcast_reaches_only_the_plain_endpoints() {
    let mut k = kernel();
    let from = k.register_trigger(0, Rights::ALL, caller()).unwrap();
    let plain = register(&mut k, 1, signal_instance("ping", None));
    let tool = register(&mut k, 2, signal_instance("*", Some(true)));
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    let charged = k.admission_charges();
    // `*` subscribes to every name, and is still skipped: only the plain
    // endpoint gets a round.
    let turns = k.signal_named(&caller_turn, "ping", 2, |_, _| true, || true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), plain);
    for turn in turns {
        k.fail(turn);
    }
    let state = k.state(tool).expect("state");
    assert_eq!(state.fires(), 0);
    assert_eq!(state.inflight(), 0);
    let state = k.state(plain).expect("state");
    assert_eq!(state.fires(), 1);
    assert_eq!(state.inflight(), 0);
    assert_eq!(k.admission_charges(), (charged.0 + 1, 0));
    // The host broadcast behaves the same.
    let turns = k.deliver(
        Event::Signal {
            name: "ping".into(),
        },
        3,
        |_| true,
    );
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), plain);
    for turn in turns {
        k.fail(turn);
    }
    assert_eq!(k.state(tool).expect("state").fires(), 0);
    // And the call reaches the call-only endpoint.
    let (child, _reply) = k
        .call(&caller_turn, tool, json!({}), 4, |_, _| true, || true)
        .expect("the call is delivered");
    assert_eq!(child.source(), tool);
    k.fail(child);
    k.fail(caller_turn);
}

#[test]
fn unknown_fields_are_still_refused_and_call_only_needs_a_signal_source() {
    let mut k = kernel();
    // An unknown field in the signal object, and one next to `call_only`.
    let mut value = serde_json::to_value(signal_instance("ping", Some(true))).unwrap();
    value["source"]["signal"]["extra"] = json!(1);
    assert!(serde_json::from_value::<TriggerConfig>(value).is_err());
    let mut value = serde_json::to_value(signal_instance("ping", Some(true))).unwrap();
    value["source"]["call_onlyx"] = json!(true);
    assert!(serde_json::from_value::<TriggerConfig>(value).is_err());
    // `call_only` on a source that is not a signal source is refused.
    for kind in [
        SourceKind::Once,
        SourceKind::Periodic,
        SourceKind::Condition,
        SourceKind::External,
    ] {
        let mut c = signal_instance("ping", Some(true));
        c.source.kind = kind;
        c.source.signal = None;
        match kind {
            SourceKind::Once => c.source.at_ms = Some(1_000),
            SourceKind::Periodic => c.source.period_ms = Some(1_000),
            SourceKind::Condition => {
                c.source.condition = Some(ConditionSpec {
                    r#ref: "x".to_string(),
                    ..Default::default()
                })
            }
            SourceKind::External => {
                c.source.external = Some(ExternalSpec {
                    channel: "x".to_string(),
                })
            }
            SourceKind::Signal => {}
            // FrameChange is also not a signal source; this loop covers the
            // pre-existing variants and the compiler needs the new arm here.
            SourceKind::FrameChange => {}
        }
        let error = k
            .register_config(1, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .expect_err("only a signal source can be call-only");
        assert!(
            rules(error).contains(&"source.call_only.only_signal"),
            "{kind:?}"
        );
    }
    // `false` and `null` on another source are what they always were.
    for (slot, call_only) in [(1, None), (2, Some(false))] {
        let mut c = signal_instance("ping", call_only);
        c.source.kind = SourceKind::External;
        c.source.signal = None;
        c.source.external = Some(ExternalSpec {
            channel: "x".to_string(),
        });
        assert!(
            k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
                .is_ok()
        );
    }
    // A signal source named `*` reads `true`.
    let c = signal_instance("*", Some(true));
    assert!(c.source.is_call_only());
    assert!(
        k.register_config(3, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .is_ok()
    );
}

#[test]
fn a_call_only_endpoint_needs_the_star_name() {
    let mut k = kernel();
    let instances = k.live_instances();
    k.drain_events();
    // A name other than `*` is one no call reaches: the configuration is
    // refused, and nothing is created.
    let error = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_instance("ping", Some(true))),
            0,
        )
        .expect_err("a name no call reaches");
    assert!(rules(error).contains(&"source.call_only.only_star"));
    assert_eq!(k.live_instances(), instances);
    assert!(k.drain_events().is_empty());
    // The slot is still free: `*` registers there, and the call arrives.
    let tool = register(&mut k, 1, signal_instance("*", Some(true)));
    let from = k.register_trigger(2, Rights::ALL, caller()).unwrap();
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    let (child, _reply) = k
        .call(&caller_turn, tool, json!({}), 2, |_, _| true, || true)
        .expect("the call is delivered");
    assert_eq!(child.source(), tool);
    k.fail(child);
    k.fail(caller_turn);
    // Absent and `false` are not bound to the name.
    for (slot, call_only) in [(3, None), (4, Some(false))] {
        let h = register(&mut k, slot, signal_instance("ping", call_only));
        let config = k.config(h).expect("the configuration");
        assert!(!config.source.is_call_only());
        assert_eq!(config.source.signal.as_ref().expect("signal").name, "ping");
    }
}
