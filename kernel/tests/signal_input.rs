//! The payload of the signal that woke a round, as the source of an input
//! block: `source: "signal"` on a block that yields text.
use hyperreactor_kernel::{
    Kernel, Rights, Ring,
    contract::{
        ConfigVersion, TriggerConfig,
        config::{BlockKind, BlockSpec, ConditionSpec, ExternalSpec, SignalSpec, SourceKind},
    },
    harness::schema,
    inference::Protocol,
    prompt::{CachePoint, SIGNAL_FEED_ID_OFFSET},
    timing::Window,
    triggers::{Event, RegisterError, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn point(tag: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role": "system", "content": tag})],
        vec![schema()],
        Protocol::Functions,
    )
    .expect("a committed prefix")
}
fn text_block(text: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Text,
        text: text.to_string(),
        ..Default::default()
    }
}
fn signal_block() -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Program,
        source: Some("signal".to_string()),
        ..Default::default()
    }
}
/// A Trigger woken by any signal, with the given input blocks.
fn signal_instance(blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: "*".to_string(),
    });
    c.input.blocks = blocks;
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
/// The texts of the round's suffix, in block order.
fn texts(request: &Value) -> Vec<String> {
    request["input"]
        .as_array()
        .expect("input")
        .last()
        .expect("the suffix of the round")["content"]
        .as_array()
        .expect("content")
        .iter()
        .filter_map(|part| part["text"].as_str().map(str::to_string))
        .collect()
}
fn rules(error: RegisterError) -> Vec<&'static str> {
    match error {
        RegisterError::Invalid(violations) => violations.into_iter().map(|v| v.rule).collect(),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_signal_block_carries_the_payload_into_the_prompt() {
    let mut k = Kernel::new(4);
    let from = k.register_trigger(0, Rights::ALL, caller()).unwrap();
    let to = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_instance(vec![text_block("static"), signal_block()])),
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(to, point("sys")));
    // The block is bound as a text feed of its own, between the positions of
    // the blocks and the capture feeds.
    let feeds: Vec<u32> = k.feeds(to).unwrap().map(|feed| feed.id).collect();
    assert_eq!(feeds, [1 | SIGNAL_FEED_ID_OFFSET]);
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    // A string payload is the text itself.
    let child = k
        .signal_with(&caller_turn, to, json!("hello"), 2, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    let request = k
        .responses_request(&child, 2, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(texts(&request), ["static", "hello"]);
    k.fail(child);
    // Any other JSON is compact text.
    let child = k
        .signal_with(
            &caller_turn,
            to,
            json!({"a": 1, "b": [true, null]}),
            3,
            |_, _| true,
            || true,
        )
        .unwrap()
        .expect("the signal is delivered");
    let request = k
        .responses_request(&child, 3, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(texts(&request), ["static", r#"{"a":1,"b":[true,null]}"#]);
    k.fail(child);
    // No payload: empty text, and nothing is added.
    let child = k
        .signal(&caller_turn, to, 4, |_, _| true, || true)
        .expect("the signal is delivered");
    let request = k
        .responses_request(&child, 4, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(texts(&request), ["static"]);
    k.fail(child);
    k.fail(caller_turn);
}

#[test]
fn a_signal_block_is_refused_on_other_sources() {
    let mut k = Kernel::new(4);
    for kind in [SourceKind::Once, SourceKind::Periodic, SourceKind::Condition] {
        let mut c = signal_instance(vec![signal_block()]);
        c.source.kind = kind;
        c.source.signal = None;
        match kind {
            SourceKind::Once => c.source.at_ms = Some(1_000),
            SourceKind::Periodic => c.source.period_ms = Some(1_000),
            _ => {
                c.source.condition = Some(ConditionSpec {
                    r#ref: "x".to_string(),
                    ..Default::default()
                })
            }
        }
        let error = k
            .register_config(1, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .expect_err("a Trigger that is not woken by a signal reads no payload");
        assert!(rules(error).contains(&"input.blocks.source.signal_source"), "{kind:?}");
    }
    // An external event may read it.
    let mut c = signal_instance(vec![signal_block()]);
    c.source.kind = SourceKind::External;
    c.source.signal = None;
    c.source.external = Some(ExternalSpec {
        channel: "x".to_string(),
    });
    assert!(
        k.register_config(1, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .is_ok()
    );
    // A block kind that yields no text takes no signal source.
    let mut c = signal_instance(vec![BlockSpec {
        kind: BlockKind::Image,
        source: Some("signal".to_string()),
        ..Default::default()
    }]);
    c.source.kind = SourceKind::External;
    c.source.signal = None;
    c.source.external = Some(ExternalSpec {
        channel: "x".to_string(),
    });
    let error = k
        .register_config(2, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
        .expect_err("an image block takes a feed");
    assert!(rules(error).contains(&"input.blocks.source.kind"));
}

#[test]
fn unknown_source_shapes_are_refused() {
    let mut k = Kernel::new(4);
    for source in ["signal:x", "Signal", "signals", "signal ", ""] {
        let mut c = signal_instance(vec![BlockSpec {
            kind: BlockKind::Program,
            source: Some(source.to_string()),
            ..Default::default()
        }]);
        c.source.kind = SourceKind::External;
        c.source.signal = None;
        c.source.external = Some(ExternalSpec {
            channel: "x".to_string(),
        });
        let error = k
            .register_config(1, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .expect_err("not a source");
        let rules = rules(error);
        assert!(
            rules.contains(&"input.blocks.source.syntax")
                || rules.contains(&"input.blocks.source.format"),
            "{source:?}: {rules:?}"
        );
    }
    // The source is a name, never an object.
    let mut value = serde_json::to_value(signal_instance(vec![signal_block()])).unwrap();
    value["input"]["blocks"][0]["source"] = json!({"kind": "signal"});
    assert!(serde_json::from_value::<TriggerConfig>(value).is_err());
    // The existing spellings still validate.
    for (kind, source) in [
        (BlockKind::Receipts, "receipts"),
        (BlockKind::Sql, "sql:q"),
        (BlockKind::Program, "program:17.predict"),
    ] {
        let mut c = signal_instance(vec![BlockSpec {
            kind,
            source: Some(source.to_string()),
            ..Default::default()
        }]);
        c.source.kind = SourceKind::External;
        c.source.signal = None;
        c.source.external = Some(ExternalSpec {
            channel: "x".to_string(),
        });
        let checked = hyperreactor_kernel::contract::validate(&c);
        assert!(checked.is_ok(), "{source}: {checked:?}");
    }
}
#[test]
fn a_signal_block_binds_again_after_a_replacement() {
    let mut k = Kernel::new(4);
    let from = k.register_trigger(0, Rights::ALL, caller()).unwrap();
    let to = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(signal_instance(vec![text_block("static")])),
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(to, point("sys")));
    let caller_turn = k.trigger(from, Event::External, 1, || true).unwrap();
    // A round is in flight while the host replaces the configuration.
    let in_flight = k
        .signal(&caller_turn, to, 2, |_, _| true, || true)
        .expect("the signal is delivered");
    k.replace_config(
        to,
        Arc::new(signal_instance(vec![text_block("static"), signal_block()])),
        ConfigVersion::new(2).unwrap(),
        3,
    )
    .unwrap();
    // The round in flight keeps the recipe it was emitted with.
    let request = k
        .responses_request(&in_flight, 3, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(texts(&request), ["static"]);
    k.fail(in_flight);
    // The next round reads the payload through the new block.
    let child = k
        .signal_with(&caller_turn, to, json!("late"), 4, |_, _| true, || true)
        .unwrap()
        .expect("the signal is delivered");
    let request = k
        .responses_request(&child, 4, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(texts(&request), ["static", "late"]);
    k.fail(child);
    k.fail(caller_turn);
}
