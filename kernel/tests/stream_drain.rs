//! Bounded stream drain tests: backlog, sealing, bounds, closure, fairness.
//!
//! Every stream is synthetic. The sink is the real protocol parser of
//! `host::parser`, fed through the same mapping the host uses, so an
//! instruction that is sealed in these tests is one the host would dispatch.

use hyperreactor_kernel::{
    host::{
        intent::{Intent, IntentKind, Op, Target},
        parser::{Event as ParseEvent, ParseError, Parser},
        payload_budget::{
            HostAcceptedPayloadBudget, PayloadBudgetRefusal, PayloadBudgetScope, PayloadPool,
        },
    },
    inference::Protocol,
    stream_drain::{
        ChannelSource, DrainLimits, Limit, Sealed, Signal, Source, StreamDrain, event_bytes,
        testing::{ManualClock, QueueSource},
    },
    transport::{EventSink, TransportEvent},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc,
};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A stand-in for the host's sink: the real parser, the events it was given
/// and the intents it sealed.
struct HostSink {
    parser: Parser,
    seen: Vec<(u64, TransportEvent)>,
    intents: Vec<Intent>,
    error: Option<ParseError>,
    text: String,
}

impl HostSink {
    fn new(protocol: Protocol) -> Self {
        Self {
            parser: Parser::new(protocol),
            seen: Vec::new(),
            intents: Vec::new(),
            error: None,
            text: String::new(),
        }
    }

    /// The closure the drain calls: one event in, one signal out.
    fn sink(&mut self) -> impl FnMut(u64, TransportEvent) -> Signal + '_ {
        move |seq, event| {
            self.seen.push((seq, event.clone()));
            if let TransportEvent::TextDelta(fragment) = &event {
                self.text.push_str(fragment);
            }
            match event {
                TransportEvent::Cancelled => return Signal::Aborted,
                TransportEvent::Failed { .. } => return Signal::Failed,
                _ => {}
            }
            let call_id = sealing_call_id(&event);
            let step = self.parser.feed(seq, &parse_event(&event));
            self.intents.extend(step.intents().iter().cloned());
            if let Some(error) = step.error() {
                self.error = Some(error.clone());
                return Signal::Failed;
            }
            if matches!(event, TransportEvent::Completed { .. })
                || step
                    .intents()
                    .iter()
                    .any(|intent| matches!(intent.kind, IntentKind::End))
            {
                return Signal::Terminal;
            }
            match step.intents().first() {
                Some(first) => {
                    let mut sealed = Sealed::new(seq, first.seq).with_intents(step.intents().len());
                    if let Some(call_id) = call_id {
                        sealed = sealed.with_call_id(call_id);
                    }
                    Signal::Sealed(sealed)
                }
                None => Signal::Continue,
            }
        }
    }
}

/// The transport event onto the parser's own event, as the host maps it.
fn parse_event(event: &TransportEvent) -> ParseEvent {
    match event {
        TransportEvent::TextDelta(text) => ParseEvent::TextDelta(text.clone()),
        TransportEvent::ItemAdded(value) => ParseEvent::ItemAdded(value.clone()),
        TransportEvent::ItemDone(value) => ParseEvent::ItemDone(value.clone()),
        TransportEvent::FunctionArgsDelta { call_id, delta } => ParseEvent::FunctionArgsDelta {
            call_id: call_id.clone(),
            delta: delta.clone(),
        },
        TransportEvent::FunctionArgsDone {
            call_id,
            name,
            arguments,
        } => ParseEvent::FunctionArgsDone {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        },
        TransportEvent::ReasoningDelta(text) => ParseEvent::ReasoningDelta(text.clone()),
        TransportEvent::Completed { usage } => ParseEvent::Completed { usage: usage.clone() },
        TransportEvent::Failed { error } => ParseEvent::Failed { error: error.clone() },
        TransportEvent::Cancelled => ParseEvent::Failed {
            error: "cancelled".to_owned(),
        },
        TransportEvent::Other { event, data } => ParseEvent::Other {
            event: event.clone(),
            data: data.clone(),
        },
    }
}

/// The call a sealing event belongs to, as the host reads it.
fn sealing_call_id(event: &TransportEvent) -> Option<String> {
    match event {
        TransportEvent::FunctionArgsDone { call_id, .. } => Some(call_id.clone()),
        TransportEvent::ItemDone(value) => {
            let item = value
                .get("item")
                .filter(|item| item.is_object())
                .unwrap_or(value);
            item["call_id"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .map(str::to_owned)
        }
        _ => None,
    }
}

fn reasoning(index: usize) -> TransportEvent {
    TransportEvent::ReasoningDelta(format!("thinking about step {index}"))
}

fn text(fragment: &str) -> TransportEvent {
    TransportEvent::TextDelta(fragment.to_owned())
}

fn args_delta(call_id: &str, delta: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDelta {
        call_id: call_id.to_owned(),
        delta: delta.to_owned(),
    }
}

/// A sealed click: the tool call of the unified command mode.
fn click(call_id: &str, x: i32, y: i32) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: "click".to_owned(),
        arguments: format!(r#"{{"x":{x},"y":{y}}}"#),
    }
}

/// An event of exactly `size` payload bytes.
fn sized(size: usize) -> TransportEvent {
    TransportEvent::TextDelta("x".repeat(size))
}

fn assert_click(intent: &Intent, seq: u64, x: i32, y: i32) {
    assert_eq!(intent.seq, seq, "{intent:?}");
    let Some(effect) = intent.effect() else {
        panic!("expected an effect, got {intent:?}");
    };
    assert_eq!(effect.op, Op::Click, "{intent:?}");
    assert_eq!(effect.target, Target::Point { x, y }, "{intent:?}");
}

/// Counts the wakes a drain sends.
#[derive(Clone, Default)]
struct Wakes(Arc<AtomicUsize>);

impl Wakes {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn waker(&self) -> impl FnMut() + Send + 'static {
        let cell = self.0.clone();
        move || {
            cell.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// A drain whose clock stands still: only the event and byte bounds can
/// truncate a batch, so every expectation is exact.
fn still_drain(wakes: &Wakes) -> StreamDrain {
    StreamDrain::with_clock(wakes.waker(), ManualClock::new(0).reader())
}

/// A clock that advances by `step_us` on every reading: the first reading is
/// `start_us`, the second `start_us + step_us`, and so on.
fn ticking(start_us: u64, step_us: u64) -> impl FnMut() -> u64 + Send + 'static {
    let cell = Arc::new(AtomicU64::new(start_us));
    move || {
        let now = cell.load(Ordering::SeqCst);
        cell.store(now.wrapping_add(step_us), Ordering::SeqCst);
        now
    }
}

// ---------------------------------------------------------------------------
// Backlog and sealing
// ---------------------------------------------------------------------------

#[test]
fn an_action_behind_reasoning_fragments_is_sealed_in_the_first_batch() {
    for fragments in [0usize, 1, 8, 32, 128] {
        let mut source = QueueSource::new();
        source.push_all((0..fragments).map(reasoning));
        source.push(click("call-1", 10, 20));
        let wakes = Wakes::default();
        let mut drain = still_drain(&wakes);
        let mut sink = HostSink::new(Protocol::Functions);

        let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

        assert_eq!(batch.events, fragments + 1, "{fragments} fragments");
        let bytes: usize = (0..fragments)
            .map(|index| event_bytes(&reasoning(index)))
            .sum::<usize>()
            + event_bytes(&click("call-1", 10, 20));
        assert_eq!(batch.bytes, bytes, "{fragments} fragments");
        assert_eq!(
            batch.sealed,
            Some(Sealed::new(fragments as u64 + 1, 1).with_call_id("call-1")),
            "{fragments} fragments"
        );
        assert!(!batch.terminal && !batch.closed && !batch.failed && !batch.aborted);
        assert!(!batch.ended(), "{fragments} fragments");
        assert!(!batch.has_more(), "{fragments} fragments");
        assert_eq!(batch.truncated_by, None, "{fragments} fragments");
        assert_eq!(batch.last_seq, fragments as u64 + 1);
        assert_eq!(wakes.count(), 0);
        assert_eq!(sink.seen.len(), fragments + 1);
        assert_eq!(sink.intents.len(), 1, "{fragments} fragments");
        assert_click(&sink.intents[0], 1, 10, 20);
    }
}

#[test]
fn one_event_per_call_is_what_the_host_does_today() {
    let mut source = QueueSource::new();
    source.push_all((0..32).map(reasoning));
    source.push(click("call-1", 10, 20));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let one = DrainLimits::new(1, usize::MAX, u64::MAX);

    let mut calls = 0;
    let batch = loop {
        let batch = drain.drain(&mut source, sink.sink(), one, 0);
        calls += 1;
        if batch.sealed.is_some() {
            break batch;
        }
        assert_eq!(batch.events, 1, "call {calls}");
        assert_eq!(batch.truncated_by, Some(Limit::Events), "call {calls}");
        assert!(batch.has_more(), "call {calls}");
        assert!(
            sink.intents.is_empty(),
            "nothing is dispatched before the call is sealed"
        );
    };
    assert_eq!(calls, 33, "32 fragments and the action take 33 calls");
    assert_eq!(batch.sealed, Some(Sealed::new(33, 1).with_call_id("call-1")));
    assert_eq!(batch.truncated_by, None);
    assert_click(&sink.intents[0], 1, 10, 20);
}

#[test]
fn reasoning_and_mergeable_text_travel_in_the_same_batch() {
    let mut source = QueueSource::new();
    source.push_all((0..4).map(reasoning));
    source.push(text("Hello "));
    source.push(text("world"));
    source.push(TransportEvent::ItemAdded(json!({
        "type": "function_call",
        "call_id": "call-1",
        "name": "click",
        "arguments": "",
    })));
    source.push(TransportEvent::FunctionArgsDone {
        call_id: "call-1".to_owned(),
        name: String::new(),
        arguments: r#"{"x":1,"y":2}"#.to_owned(),
    });
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 8);
    assert_eq!(batch.sealed, Some(Sealed::new(8, 1).with_call_id("call-1")));
    assert_eq!(sink.text, "Hello world");
    assert_eq!(sink.intents.len(), 1);
    assert_click(&sink.intents[0], 1, 1, 2);
}

#[test]
fn several_actions_in_one_fragment_are_all_sealed_by_that_event() {
    let mut source = QueueSource::new();
    source.push(text("C 1 2; C 3 4; S hello;"));
    source.push_all((0..3).map(reasoning));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Compact);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 1);
    assert_eq!(batch.sealed, Some(Sealed::new(1, 1).with_intents(3)));
    assert_eq!(batch.backlog, 3, "what follows the seal stays queued");
    assert!(batch.has_more());
    assert_eq!(batch.truncated_by, None);
    assert_eq!(sink.intents.len(), 3);
    assert_click(&sink.intents[0], 1, 1, 2);
    assert_click(&sink.intents[1], 2, 3, 4);
    assert!(matches!(
        &sink.intents[2].kind,
        IntentKind::Effect(effect) if effect.op == Op::Speak
    ));

    let next = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(next.events, 3);
    assert_eq!(next.sealed, None);
    assert!(!next.has_more());
}

#[test]
fn a_seal_returns_at_once_even_with_a_large_backlog() {
    let mut source = QueueSource::new();
    source.push(reasoning(0));
    source.push(click("call-1", 10, 20));
    source.push_all((1..=100).map(reasoning));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::UNLIMITED, 0);

    assert_eq!(batch.events, 2);
    assert_eq!(batch.sealed, Some(Sealed::new(2, 1).with_call_id("call-1")));
    assert_eq!(batch.backlog, 100);
    assert!(batch.has_more());
    assert_eq!(batch.truncated_by, None, "a seal is not a truncation");
    assert_eq!(sink.seen.len(), 2, "the drain does not read past the seal");
}

#[test]
fn partial_arguments_stay_in_the_parser_and_the_next_call_continues() {
    let mut source = QueueSource::new();
    source.push(args_delta("call-1", r#"{"x":10,"#));
    source.push(args_delta("call-1", r#""y":20"#));
    source.push(args_delta("call-1", "}"));
    source.push(TransportEvent::FunctionArgsDone {
        call_id: "call-1".to_owned(),
        name: "click".to_owned(),
        arguments: String::new(),
    });
    source.push(click("call-2", 1, 1));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let two = DrainLimits::new(2, usize::MAX, u64::MAX);

    let first = drain.drain(&mut source, sink.sink(), two, 0);
    assert_eq!(first.events, 2);
    assert_eq!(first.sealed, None, "an unsealed call is not an instruction");
    assert!(sink.intents.is_empty(), "nothing is dispatched");
    assert_eq!(
        sink.parser.finish(),
        Err(ParseError::Incomplete),
        "the fragments are still in the parser"
    );

    let second = drain.drain(&mut source, sink.sink(), two, 0);
    assert_eq!(second.events, 2, "the third fragment and the sealing event");
    assert_eq!(second.sealed, Some(Sealed::new(4, 1).with_call_id("call-1")));
    assert!(!second.truncated());
    assert!(second.has_more());
    assert_eq!(sink.intents.len(), 1);
    assert_click(&sink.intents[0], 1, 10, 20);

    let third = drain.drain(&mut source, sink.sink(), two, 0);
    assert_eq!(third.events, 1);
    assert_eq!(third.sealed, Some(Sealed::new(5, 2).with_call_id("call-2")));
    assert_eq!(sink.seen.len(), 5, "every event was taken exactly once");
}

#[test]
fn a_compact_command_is_sealed_only_by_its_semicolon() {
    let mut source = QueueSource::new();
    source.push(text("C 1 "));
    source.push(text("2;"));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Compact);
    let one = DrainLimits::new(1, usize::MAX, u64::MAX);

    let first = drain.drain(&mut source, sink.sink(), one, 0);
    assert_eq!(first.events, 1);
    assert_eq!(first.sealed, None);
    assert!(sink.intents.is_empty());

    let second = drain.drain(&mut source, sink.sink(), one, 0);
    assert_eq!(second.events, 1);
    assert_eq!(second.sealed, Some(Sealed::new(2, 1)));
    assert_click(&sink.intents[0], 1, 1, 2);
}

#[test]
fn a_call_that_never_seals_ends_with_the_stream() {
    let mut source = QueueSource::new();
    source.push(args_delta("call-1", r#"{"x":10,"#));
    source.push(args_delta("call-1", r#""y":20"#));
    source.close();
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 2);
    assert_eq!(batch.sealed, None);
    assert!(batch.closed);
    assert!(batch.ended());
    assert!(!batch.has_more());
    assert_eq!(wakes.count(), 1);
    assert!(sink.intents.is_empty());
    assert_eq!(sink.parser.finish(), Err(ParseError::Incomplete));
}

// ---------------------------------------------------------------------------
// Cancellation, failure, closure
// ---------------------------------------------------------------------------

#[test]
fn a_cancelled_stream_stops_the_batch_and_reports_the_abort() {
    let mut source = QueueSource::new();
    source.push_all((0..3).map(reasoning));
    source.push(TransportEvent::Cancelled);
    source.push_all((0..5).map(reasoning));
    source.push(click("call-1", 10, 20));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 4);
    assert!(batch.aborted);
    assert!(batch.ended());
    assert!(!batch.terminal && !batch.failed && !batch.closed);
    assert_eq!(batch.sealed, None);
    assert_eq!(batch.backlog, 6, "what follows the cancellation is not taken");
    assert!(batch.has_more());
    assert_eq!(wakes.count(), 0, "an abort is handled in this step");
    assert!(sink.intents.is_empty());
}

#[test]
fn a_host_that_aborts_from_inside_the_sink_stops_the_batch() {
    let mut source = QueueSource::new();
    source.push_all((0..10).map(reasoning));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);

    // The round lost its turn after the second event.
    let batch = drain.drain(
        &mut source,
        |seq, _event| {
            if seq >= 2 {
                Signal::Aborted
            } else {
                Signal::Continue
            }
        },
        DrainLimits::default(),
        0,
    );

    assert_eq!(batch.events, 2);
    assert!(batch.aborted);
    assert_eq!(batch.backlog, 8);
    assert_eq!(wakes.count(), 0);
}

#[test]
fn a_failed_event_stops_the_batch() {
    let mut source = QueueSource::new();
    source.push_all((0..2).map(reasoning));
    source.push(TransportEvent::Failed {
        error: "upstream said no".to_owned(),
    });
    source.push(click("call-1", 10, 20));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 3);
    assert!(batch.failed);
    assert!(batch.ended());
    assert!(!batch.terminal && !batch.aborted && !batch.closed);
    assert_eq!(batch.sealed, None);
    assert_eq!(batch.backlog, 1);
    assert_eq!(wakes.count(), 0);
    assert!(sink.intents.is_empty());
}

#[test]
fn a_parser_error_stops_the_batch_and_is_kept() {
    let mut source = QueueSource::new();
    source.push(reasoning(0));
    source.push(TransportEvent::FunctionArgsDone {
        call_id: "call-1".to_owned(),
        name: "click".to_owned(),
        arguments: "not json".to_owned(),
    });
    source.push(click("call-2", 1, 1));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 2);
    assert!(batch.failed);
    assert_eq!(batch.sealed, None);
    assert_eq!(sink.error, Some(ParseError::Malformed));
    assert!(sink.intents.is_empty());
    assert_eq!(batch.backlog, 1, "the drain does not feed a closed parser");
}

#[test]
fn a_broken_stream_closes_the_batch_and_wakes_once() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    // Nothing queued, the producer is gone: a stream that is over has to
    // settle although its queue is empty.
    let mut source = QueueSource::new();
    source.close();
    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(batch.events, 0);
    assert!(batch.closed);
    assert!(batch.ended());
    assert!(!batch.has_more());
    assert_eq!(batch.truncated_by, None);
    assert_eq!(wakes.count(), 1);
    assert!(drain.is_closed());

    // A second call reports the same and does not wake again.
    let again = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(again.events, 0);
    assert!(again.closed);
    assert_eq!(wakes.count(), 1);
}

#[test]
fn a_closed_queue_yields_what_it_holds_and_reports_the_close() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..3).map(reasoning));
    source.close();

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 3);
    assert!(batch.closed, "the close is seen once the queue is empty");
    assert!(!batch.has_more());
    assert_eq!(wakes.count(), 1);
    assert_eq!(sink.seen.len(), 3);
}

#[test]
fn a_bound_before_a_close_reports_the_bound_first() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(reasoning));
    source.close();
    let four = DrainLimits::new(4, usize::MAX, u64::MAX);

    let first = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(first.events, 4);
    assert_eq!(first.truncated_by, Some(Limit::Events));
    assert!(!first.closed, "events are still queued");
    assert_eq!(wakes.count(), 0);

    let second = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(second.events, 4);
    assert_eq!(second.truncated_by, Some(Limit::Events));
    assert!(!second.closed);

    let third = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(third.events, 2);
    assert_eq!(third.truncated_by, None);
    assert!(third.closed);
    assert_eq!(wakes.count(), 1);
    assert_eq!(sink.seen.len(), 10);
}

#[test]
fn a_terminal_event_ends_the_batch_and_the_close_is_seen_next() {
    // What follows the completion stays queued: the drain does not read past
    // the terminal state.
    let mut source = QueueSource::new();
    source.push_all((0..4).map(reasoning));
    source.push(TransportEvent::Completed { usage: None });
    source.push_all((0..3).map(reasoning));
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 5);
    assert!(batch.terminal);
    assert!(batch.ended());
    assert!(!batch.closed);
    assert_eq!(batch.sealed, None, "the end marker is not an instruction");
    assert_eq!(batch.backlog, 3);
    assert!(batch.has_more());
    assert_eq!(wakes.count(), 0);
    assert_eq!(sink.parser.finish(), Ok(()));

    // The transport closes its channel after the terminal event. A stream
    // that is over settles on the next call, with nothing queued.
    let mut source = QueueSource::new();
    source.push_all((0..2).map(reasoning));
    source.push(TransportEvent::Completed { usage: None });
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(batch.events, 3);
    assert!(batch.terminal);
    assert!(!batch.closed);
    assert_eq!(wakes.count(), 0);

    source.close();
    let after = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(after.events, 0);
    assert!(after.closed);
    assert!(!after.terminal);
    assert_eq!(wakes.count(), 1);
}

#[test]
fn an_overflowing_queue_is_reported() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let mut lossy = QueueSource::bounded(4);
    let kept = (0..6).filter(|index| lossy.push(reasoning(*index))).count();
    assert_eq!(kept, 4);
    assert_eq!(lossy.dropped(), 2);
    let batch = drain.drain(&mut lossy, sink.sink(), DrainLimits::default(), 0);
    assert!(batch.overflowed, "two events were dropped by the queue");
    assert_eq!(batch.events, 4);
    assert!(!batch.closed);

    let mut whole = QueueSource::new();
    whole.push_all((0..6).map(reasoning));
    let batch = drain.drain(&mut whole, sink.sink(), DrainLimits::default(), 0);
    assert!(!batch.overflowed);
    assert_eq!(batch.events, 6);
}

#[test]
fn an_empty_queue_takes_nothing() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 0);
    assert_eq!(batch.bytes, 0);
    assert_eq!(batch.last_seq, 0);
    assert!(!batch.closed && !batch.terminal && !batch.failed && !batch.aborted);
    assert!(!batch.has_more());
    assert!(!batch.truncated());
    assert_eq!(wakes.count(), 0);
    assert!(sink.seen.is_empty());
}

// ---------------------------------------------------------------------------
// Bounds
// ---------------------------------------------------------------------------

#[test]
fn the_event_bound_truncates_and_reports_itself() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(reasoning));
    let four = DrainLimits::new(4, usize::MAX, u64::MAX);

    let first = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(first.events, 4);
    assert_eq!(first.truncated_by, Some(Limit::Events));
    assert!(first.truncated());
    assert_eq!(first.backlog, 6);
    assert!(first.has_more());

    let second = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(second.events, 4);
    assert_eq!(second.truncated_by, Some(Limit::Events));
    assert_eq!(second.backlog, 2);

    let third = drain.drain(&mut source, sink.sink(), four, 0);
    assert_eq!(third.events, 2);
    assert_eq!(third.truncated_by, None, "nothing was left to cut off");
    assert!(!third.has_more());
    assert_eq!(sink.seen.len(), 10);
}

#[test]
fn a_queue_of_exactly_the_bound_is_not_truncated() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..4).map(reasoning));

    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(4, usize::MAX, u64::MAX),
        0,
    );

    assert_eq!(batch.events, 4);
    assert_eq!(batch.truncated_by, None);
}

#[test]
fn a_bound_of_zero_still_takes_one_event() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..3).map(reasoning));

    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(0, usize::MAX, u64::MAX),
        0,
    );

    assert_eq!(batch.events, 1, "no bound can stall a stream");
    assert_eq!(batch.truncated_by, Some(Limit::Events));
    assert_eq!(batch.backlog, 2);
}

#[test]
fn the_byte_bound_truncates_and_reports_itself() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(|_| sized(40)));
    let hundred = DrainLimits::new(usize::MAX, 100, u64::MAX);

    let first = drain.drain(&mut source, sink.sink(), hundred, 0);
    assert_eq!(first.events, 3, "the bound is checked between events");
    assert_eq!(first.bytes, 120, "the last event may pass the bound");
    assert_eq!(first.truncated_by, Some(Limit::Bytes));
    assert_eq!(first.backlog, 7);

    let mut taken = first.events;
    loop {
        let batch = drain.drain(&mut source, sink.sink(), hundred, 0);
        taken += batch.events;
        if batch.events == 0 {
            break;
        }
    }
    assert_eq!(taken, 10, "nothing is dropped");
    assert_eq!(sink.seen.len(), 10);
}

#[test]
fn an_event_larger_than_the_byte_bound_is_still_taken() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push(sized(4096));
    source.push(sized(16));

    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(usize::MAX, 1, u64::MAX),
        0,
    );

    assert_eq!(batch.events, 1);
    assert_eq!(batch.bytes, 4096);
    assert_eq!(batch.truncated_by, Some(Limit::Bytes));
    assert_eq!(batch.backlog, 1);
}

#[test]
fn the_event_bound_is_reported_before_the_byte_bound() {
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(|_| sized(40)));

    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(4, 100, u64::MAX),
        0,
    );

    assert_eq!(batch.events, 3);
    assert_eq!(batch.truncated_by, Some(Limit::Bytes));
}

#[test]
fn the_time_bound_truncates_and_reports_itself() {
    let wakes = Wakes::default();
    // Read once before every event but the first: 1000, 1100, 1200, ...
    let mut drain = StreamDrain::with_clock(wakes.waker(), ticking(1_000, 100));
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(reasoning));
    let two_hundred = DrainLimits::new(usize::MAX, usize::MAX, 200);

    let first = drain.drain(&mut source, sink.sink(), two_hundred, 1_000);

    assert_eq!(first.events, 3, "the third reading reaches the bound");
    assert_eq!(first.truncated_by, Some(Limit::Time));
    assert!(first.truncated());
    assert_eq!(first.elapsed_us, 300, "the reading after the last event");
    assert_eq!(first.backlog, 7);
    assert_eq!(wakes.count(), 0);

    // Without the time bound the rest is taken by one more call.
    let now = drain.now_us();
    let rest = drain.drain(&mut source, sink.sink(), DrainLimits::UNLIMITED, now);
    assert_eq!(rest.events, 7);
    assert_eq!(rest.truncated_by, None);
    assert_eq!(sink.seen.len(), 10);
}

#[test]
fn a_time_bound_of_zero_takes_one_event() {
    let wakes = Wakes::default();
    let mut drain = StreamDrain::with_clock(wakes.waker(), ticking(1_000, 100));
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..3).map(reasoning));

    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(usize::MAX, usize::MAX, 0),
        1_000,
    );

    assert_eq!(batch.events, 1);
    assert_eq!(batch.truncated_by, Some(Limit::Time));
    assert_eq!(batch.backlog, 2);
}

#[test]
fn a_stale_now_still_takes_one_event() {
    let wakes = Wakes::default();
    let clock = ManualClock::new(5_000);
    let mut drain = StreamDrain::with_clock(wakes.waker(), clock.reader());
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..3).map(reasoning));

    // The step began long before the drain was called: the time bound is
    // already spent when the call starts.
    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(usize::MAX, usize::MAX, 1),
        0,
    );

    assert_eq!(batch.events, 1);
    assert_eq!(batch.truncated_by, Some(Limit::Time));
    assert_eq!(batch.elapsed_us, 5_000);
}

#[test]
fn a_clock_that_stands_still_never_truncates_by_time() {
    let wakes = Wakes::default();
    let clock = ManualClock::new(5_000);
    let mut drain = StreamDrain::with_clock(wakes.waker(), clock.reader());
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..10).map(reasoning));

    // A host that injects its step time passes a clock like this one: the
    // time bound stays inert and the event and byte bounds do the work.
    let batch = drain.drain(
        &mut source,
        sink.sink(),
        DrainLimits::new(usize::MAX, usize::MAX, 1),
        5_000,
    );

    assert_eq!(batch.events, 10);
    assert_eq!(batch.truncated_by, None);
    assert_eq!(batch.elapsed_us, 0);
}

#[test]
fn unlimited_bounds_never_truncate() {
    for fragments in [32usize, 128, 512] {
        let mut source = QueueSource::new();
        source.push_all((0..fragments).map(|_| sized(4096)));
        source.push(click("call-1", 10, 20));
        let wakes = Wakes::default();
        let mut drain = still_drain(&wakes);
        let mut sink = HostSink::new(Protocol::Functions);

        let batch = drain.drain(&mut source, sink.sink(), DrainLimits::UNLIMITED, 0);

        assert_eq!(batch.events, fragments + 1, "{fragments} fragments");
        assert_eq!(batch.bytes, fragments * 4096 + event_bytes(&click("call-1", 10, 20)));
        assert_eq!(batch.truncated_by, None, "{fragments} fragments");
        assert!(!batch.has_more());
        assert_eq!(
            batch.sealed,
            Some(Sealed::new(fragments as u64 + 1, 1).with_call_id("call-1"))
        );
    }
}

// ---------------------------------------------------------------------------
// Order, completeness, fairness
// ---------------------------------------------------------------------------

#[test]
fn every_event_reaches_the_sink_once_and_in_order() {
    let events: Vec<TransportEvent> = (0..200)
        .map(|index| match index % 5 {
            0 => reasoning(index),
            1 => text(&format!("t{index}")),
            2 => args_delta("call-1", "x"),
            3 => TransportEvent::Other {
                event: format!("custom.{index}"),
                data: json!(index),
            },
            _ => TransportEvent::ItemAdded(json!({"type": "message"})),
        })
        .collect();
    let mut source = QueueSource::new();
    source.push_all(events.iter().cloned());
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    let tight = DrainLimits::new(7, 96, u64::MAX);

    let mut calls = 0;
    let mut events_taken = 0;
    let mut bytes_taken = 0;
    loop {
        let batch = drain.drain(&mut source, sink.sink(), tight, 0);
        calls += 1;
        events_taken += batch.events;
        bytes_taken += batch.bytes;
        if batch.truncated() {
            assert!(batch.has_more(), "call {calls}");
        } else {
            assert_eq!(batch.truncated_by, None);
        }
        if batch.events == 0 {
            break;
        }
    }

    let expected: Vec<(u64, TransportEvent)> = events
        .iter()
        .enumerate()
        .map(|(index, event)| (index as u64 + 1, event.clone()))
        .collect();
    assert_eq!(sink.seen, expected, "order and content of every event");
    assert_eq!(events_taken, 200);
    assert_eq!(bytes_taken, events.iter().map(event_bytes).sum::<usize>());
    assert_eq!(drain.seq(), 200);
    assert!(calls > 20, "the bounds cut the stream into many calls: {calls}");
    assert!(sink.intents.is_empty());
    assert_eq!(sink.error, None);
    assert_eq!(wakes.count(), 0);
}

#[test]
fn two_streams_alternate_and_neither_starves() {
    let limits = DrainLimits::new(16, usize::MAX, u64::MAX);
    let mut long = QueueSource::new();
    long.push_all((0..400).map(reasoning));
    long.push(click("call-long", 1, 1));
    let mut short = QueueSource::new();
    short.push_all((0..6).map(reasoning));
    short.push(click("call-short", 2, 2));
    short.push_all((0..40).map(reasoning));
    short.push(click("call-short-2", 3, 3));

    let mut long_drain = still_drain(&Wakes::default());
    let mut short_drain = still_drain(&Wakes::default());
    let mut long_sink = HostSink::new(Protocol::Functions);
    let mut short_sink = HostSink::new(Protocol::Functions);

    let mut short_sealed_on_turn = None;
    let mut long_backlog_then = 0;
    let mut long_sealed_on_turn = None;
    for turn in 0..64 {
        let long_batch = long_drain.drain(&mut long, long_sink.sink(), limits, 0);
        let short_batch = short_drain.drain(&mut short, short_sink.sink(), limits, 0);
        // A call on a non-empty queue always makes progress.
        if long_batch.events == 0 {
            assert!(!long_batch.has_more(), "long stream, turn {turn}");
        }
        if short_batch.events == 0 {
            assert!(!short_batch.has_more(), "short stream, turn {turn}");
        }
        if short_batch.sealed.is_some() && short_sealed_on_turn.is_none() {
            short_sealed_on_turn = Some(turn);
            long_backlog_then = long_batch.backlog;
        }
        if long_batch.sealed.is_some() {
            long_sealed_on_turn = Some(turn);
            break;
        }
    }

    assert_eq!(
        short_sealed_on_turn,
        Some(0),
        "the long backlog does not delay the short stream's action"
    );
    assert!(
        long_backlog_then >= 380,
        "the long stream had taken one batch only: {long_backlog_then}"
    );
    assert_eq!(long_sealed_on_turn, Some(25), "401 events at 16 per turn");
    assert_eq!(long_sink.seen.len(), 401);
    assert_eq!(long_sink.intents.len(), 1);
    assert_click(&long_sink.intents[0], 1, 1, 1);
    assert_eq!(short_sink.seen.len(), 48);
    assert_eq!(short_sink.intents.len(), 2);
    assert_click(&short_sink.intents[0], 1, 2, 2);
    assert_click(&short_sink.intents[1], 2, 3, 3);
}

#[test]
fn a_channel_source_takes_what_a_forwarding_thread_queued() {
    let (tx, rx) = mpsc::channel();
    let backlog = Arc::new(AtomicUsize::new(0));
    let counted = backlog.clone();
    let overflow = Arc::new(AtomicBool::new(false));
    let producer = std::thread::spawn(move || {
        let events = (0..32)
            .map(reasoning)
            .chain(std::iter::once(click("call-1", 10, 20)));
        for event in events {
            // Counted before the send, like the host's forwarder.
            counted.fetch_add(1, Ordering::SeqCst);
            if tx.send(event).is_err() {
                break;
            }
        }
        // The sender is dropped here: the transport closed without a
        // terminal event.
    });
    let mut source = ChannelSource::with_overflow(rx, backlog.clone(), overflow.clone());
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);
    producer.join().expect("the producer finished");
    assert_eq!(backlog.load(Ordering::SeqCst), 33);

    // A closed queue yields what it holds first.
    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(batch.events, 33);
    assert_eq!(batch.sealed, Some(Sealed::new(33, 1).with_call_id("call-1")));
    assert!(!batch.closed);
    assert!(!batch.overflowed);
    assert_eq!(backlog.load(Ordering::SeqCst), 0, "taking uncounts");
    assert_click(&sink.intents[0], 1, 10, 20);

    overflow.store(true, Ordering::SeqCst);
    let after = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);
    assert_eq!(after.events, 0);
    assert!(after.closed);
    assert!(after.overflowed);
    assert_eq!(wakes.count(), 1);
}

#[test]
fn an_open_channel_with_nothing_queued_is_not_closed() {
    let (tx, rx) = mpsc::channel::<TransportEvent>();
    let backlog = Arc::new(AtomicUsize::new(0));
    let mut source = ChannelSource::new(rx, backlog);
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 0);
    assert!(!batch.closed);
    assert!(!batch.has_more());
    assert_eq!(wakes.count(), 0);
    drop(tx);
}

#[test]
fn a_trait_object_source_drains_the_same_way() {
    let mut queue = QueueSource::new();
    queue.push_all((0..8).map(reasoning));
    queue.push(click("call-1", 10, 20));
    let source: &mut dyn Source = &mut queue;
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut sink = HostSink::new(Protocol::Functions);

    let batch = drain.drain(source, sink.sink(), DrainLimits::default(), 0);

    assert_eq!(batch.events, 9);
    assert_eq!(batch.sealed, Some(Sealed::new(9, 1).with_call_id("call-1")));
    assert_eq!(sink.intents.len(), 1);
}

#[test]
fn a_sink_may_borrow_the_sibling_fields_of_its_round() {
    // The shape `host/llm.rs` can use: the drain and the source are two
    // fields of the round, and the sink closes over the other fields only.
    struct Round {
        drain: StreamDrain,
        source: QueueSource,
        parser: Parser,
        text: String,
        intents: Vec<Intent>,
    }

    let mut round = Round {
        drain: still_drain(&Wakes::default()),
        source: QueueSource::new(),
        parser: Parser::new(Protocol::Functions),
        text: String::new(),
        intents: Vec::new(),
    };
    round.source.push_all((0..8).map(reasoning));
    round.source.push(text("done thinking"));
    round.source.push(click("call-1", 10, 20));

    let batch = round.drain.drain(
        &mut round.source,
        |seq, event| {
            if let TransportEvent::TextDelta(fragment) = &event {
                round.text.push_str(fragment);
            }
            let step = round.parser.feed(seq, &parse_event(&event));
            round.intents.extend(step.intents().iter().cloned());
            match step.intents().first() {
                Some(first) => Signal::Sealed(Sealed::new(seq, first.seq)),
                None => Signal::Continue,
            }
        },
        DrainLimits::default(),
        0,
    );

    assert_eq!(batch.events, 10);
    assert_eq!(batch.sealed, Some(Sealed::new(10, 1)));
    assert_eq!(round.text, "done thinking");
    assert_eq!(round.intents.len(), 1);
    assert_click(&round.intents[0], 1, 10, 20);
}

#[test]
fn the_default_clock_reads_on_the_base_the_drain_was_given() {
    let wakes = Wakes::default();
    let mut drain = StreamDrain::new(wakes.waker());
    let mut sink = HostSink::new(Protocol::Functions);
    let mut source = QueueSource::new();
    source.push_all((0..1000).map(reasoning));
    source.push(click("call-1", 10, 20));

    // No bound can truncate: the whole backlog is one batch.
    let now = drain.now_us();
    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::UNLIMITED, now);
    assert_eq!(batch.events, 1001);
    assert_eq!(batch.sealed, Some(Sealed::new(1001, 1).with_call_id("call-1")));

    // With the recommended bounds the time bound may or may not fire on a
    // loaded machine; what holds is that the call made progress.
    source.push_all((0..1000).map(reasoning));
    let now = drain.now_us();
    let batch = drain.drain(&mut source, sink.sink(), DrainLimits::default(), now);
    assert!(batch.events >= 1);
    assert_eq!(batch.last_seq, 1001 + batch.events as u64);
}

// ---------------------------------------------------------------------------
// Payload size
// ---------------------------------------------------------------------------

#[test]
fn event_bytes_counts_the_payload() {
    assert_eq!(event_bytes(&text("abc")), 3);
    assert_eq!(event_bytes(&reasoning(0)), "thinking about step 0".len());
    assert_eq!(event_bytes(&args_delta("call-1", r#"{"x":"#)), 6 + 5);
    assert_eq!(
        event_bytes(&click("call-1", 10, 20)),
        "call-1".len() + "click".len() + r#"{"x":10,"y":20}"#.len()
    );
    assert_eq!(event_bytes(&TransportEvent::Cancelled), 0);
    assert_eq!(
        event_bytes(&TransportEvent::Completed { usage: None }),
        0
    );
    assert_eq!(
        event_bytes(&TransportEvent::Completed {
            usage: Some(json!({"total_tokens": 12})),
        }),
        "total_tokens".len() + 8
    );
    assert_eq!(
        event_bytes(&TransportEvent::Failed {
            error: "boom".to_owned(),
        }),
        4
    );
    // A number counts 8, a boolean 1, a null 0 and a string its bytes.
    assert_eq!(
        event_bytes(&TransportEvent::Other {
            event: "ping".to_owned(),
            data: json!([1, true, null, "ab"]),
        }),
        "ping".len() + 8 + 1 + 2
    );
    let item = json!({
        "type": "function_call",
        "call_id": "c1",
        "arguments": "{}",
        "n": 1,
        "ok": true,
        "none": null,
    });
    let expected = "type".len()
        + "function_call".len()
        + "call_id".len()
        + "c1".len()
        + "arguments".len()
        + "{}".len()
        + "n".len()
        + 8
        + "ok".len()
        + 1
        + "none".len();
    assert_eq!(event_bytes(&TransportEvent::ItemDone(item.clone())), expected);
    assert_eq!(event_bytes(&TransportEvent::ItemAdded(item)), expected);
}

// ---------------------------------------------------------------------------
// Bounded payload accounting and the Host accepted-payload budget
// ---------------------------------------------------------------------------

#[test]
fn a_bounded_channel_source_releases_queued_payload_bytes_as_events_are_taken() {
    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    let item = json!({"a": 1});
    let item_bytes = serde_json::to_string(&item).expect("item serializes").len() as u64;
    assert_eq!(item_bytes, 7, "serialized JSON payload bytes");
    for event in [
        text("abcd"),
        TransportEvent::ItemDone(item),
        TransportEvent::Completed { usage: None },
        text("ef"),
    ] {
        assert!(sink.send(event), "the bounded queue accepts a small event");
    }
    assert_eq!(backlog.load(Ordering::SeqCst), 4);
    assert_eq!(queued.load(Ordering::SeqCst), 4 + 7 + 2);

    let mut source = ChannelSource::with_bounded_accounting(
        rx,
        backlog.clone(),
        overflow.clone(),
        queued.clone(),
    );
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut seen = Vec::new();
    let first = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::new(2, usize::MAX, u64::MAX),
        0,
    );
    assert_eq!(first.events, 2);
    assert_eq!(first.backlog, 2);
    assert_eq!(first.truncated_by, Some(Limit::Events));
    assert!(!first.closed && !first.overflowed);
    assert_eq!(
        queued.load(Ordering::SeqCst),
        2,
        "taken events released 4 + 7 bytes"
    );
    assert_eq!(backlog.load(Ordering::SeqCst), 2);
    assert_eq!(
        seen,
        vec![text("abcd"), TransportEvent::ItemDone(json!({"a": 1}))]
    );

    overflow.store(true, Ordering::SeqCst);
    let rest = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(rest.events, 2);
    assert_eq!(rest.backlog, 0);
    assert!(rest.overflowed, "the producer's overflow flag is reported");
    assert!(!rest.closed);
    assert_eq!(queued.load(Ordering::SeqCst), 0);
    assert_eq!(backlog.load(Ordering::SeqCst), 0);
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[2], TransportEvent::Completed { usage: None });
    assert_eq!(seen[3], text("ef"));

    drop(sink);
    let closed = drain.drain(
        &mut source,
        |_, _| Signal::Continue,
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(closed.events, 0);
    assert!(closed.closed);
    assert!(closed.overflowed);
    assert_eq!(wakes.count(), 1);
}

#[test]
fn a_global_payload_budget_charges_only_taken_events_and_releases_once() {
    let budget = Arc::new(HostAcceptedPayloadBudget::with_limits(100, 100, 100));
    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    assert!(sink.send(text("hello")));
    assert!(sink.send(text("world!")));
    assert_eq!(queued.load(Ordering::SeqCst), 11);

    let mut source = ChannelSource::with_global_payload_budget(
        rx,
        backlog.clone(),
        overflow.clone(),
        queued.clone(),
        budget.clone(),
    );
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut seen = Vec::new();
    let first = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::new(1, usize::MAX, u64::MAX),
        0,
    );
    assert_eq!(first.events, 1);
    assert_eq!(first.truncated_by, Some(Limit::Events));
    assert!(!first.budget_exceeded && first.budget_refusal.is_none());
    assert_eq!(source.budget_reserved(), 5);
    assert_eq!(
        (
            budget.reserved_normal(),
            budget.reserved_macro(),
            budget.reserved_total()
        ),
        (5, 0, 5)
    );
    assert_eq!(queued.load(Ordering::SeqCst), 6);

    let second = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(second.events, 1);
    assert!(!second.closed);
    assert!(!second.budget_exceeded && second.budget_refusal.is_none());
    assert_eq!(seen, vec![text("hello"), text("world!")]);
    assert_eq!(source.budget_reserved(), 11);
    assert_eq!(
        (
            budget.reserved_normal(),
            budget.reserved_macro(),
            budget.reserved_total()
        ),
        (11, 0, 11)
    );
    assert_eq!(queued.load(Ordering::SeqCst), 0);

    let taken = source.take_budget_reserved();
    assert_eq!(taken, 11);
    assert_eq!(
        source.budget_reserved(),
        0,
        "taking clears the source's own reservation"
    );
    assert_eq!(source.take_budget_reserved(), 0);
    assert_eq!(
        budget.reserved_total(),
        11,
        "taking does not release the Host ledger by itself"
    );
    budget.release(PayloadPool::Normal, taken);
    assert_eq!((budget.reserved_normal(), budget.reserved_total()), (0, 0));
    assert!(budget.is_idle());
    budget.release(PayloadPool::Normal, 0);
    assert!(budget.is_idle());
}

#[test]
fn a_global_payload_budget_refuses_the_event_that_crosses_the_pool_limit_without_charging_it() {
    let budget = Arc::new(HostAcceptedPayloadBudget::with_limits(5, 100, 100));
    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    for event in [text("abc"), text("def"), text("ghi")] {
        assert!(sink.send(event));
    }
    let mut source = ChannelSource::with_global_payload_budget(
        rx,
        backlog.clone(),
        overflow.clone(),
        queued.clone(),
        budget.clone(),
    );
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut seen = Vec::new();
    let refused = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(
        refused.events, 1,
        "only the event before the refused one was delivered"
    );
    assert!(refused.closed);
    assert!(refused.budget_exceeded);
    assert_eq!(
        refused.budget_refusal,
        Some(PayloadBudgetRefusal {
            scope: PayloadBudgetScope::NormalPool,
            limit_bytes: 5
        })
    );
    assert_eq!(seen, vec![text("abc")]);
    assert_eq!(
        source.budget_reserved(),
        3,
        "the refused event was not charged"
    );
    assert_eq!(
        (
            budget.reserved_normal(),
            budget.reserved_macro(),
            budget.reserved_total()
        ),
        (3, 0, 3)
    );
    assert_eq!(wakes.count(), 1);
    assert_eq!(
        backlog.load(Ordering::SeqCst),
        1,
        "events behind the refusal stay queued"
    );

    let again = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(
        again.events, 0,
        "a closed drain does not deliver another event"
    );
    assert!(again.closed && again.budget_exceeded);
    assert_eq!(again.budget_refusal, refused.budget_refusal);
    assert_eq!(seen.len(), 1);
    assert_eq!(wakes.count(), 1, "the close wake happens once");
    assert_eq!(
        queued.load(Ordering::SeqCst),
        3,
        "the refused event left the queue; the third still counts"
    );

    budget.release(PayloadPool::Normal, source.take_budget_reserved());
    assert!(budget.is_idle());

    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    assert!(sink.send(text("12345")));
    let mut fresh =
        ChannelSource::with_global_payload_budget(rx, backlog, overflow, queued, budget.clone());
    let mut fresh_drain = still_drain(&wakes);
    let accepted = fresh_drain.drain(
        &mut fresh,
        |_, _| Signal::Continue,
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(
        accepted.events, 1,
        "the released bytes are available to a later stream"
    );
    assert_eq!(fresh.budget_reserved(), 5);
    assert_eq!(budget.reserved_normal(), 5);
    budget.release(PayloadPool::Normal, fresh.take_budget_reserved());
    assert!(budget.is_idle());
}

#[test]
fn a_global_payload_budget_names_the_host_total_and_accepts_exact_and_zero_byte_events() {
    let budget = Arc::new(HostAcceptedPayloadBudget::with_limits(100, 100, 7));
    assert_eq!(budget.try_charge(PayloadPool::Macro, 3), Ok(()));
    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    for event in [
        text("ab"),
        TransportEvent::Completed { usage: None },
        text("cd"),
        text("ef"),
        text("g"),
    ] {
        assert!(sink.send(event));
    }
    let mut source = ChannelSource::with_global_payload_budget(
        rx,
        backlog.clone(),
        overflow.clone(),
        queued.clone(),
        budget.clone(),
    );
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut seen = Vec::new();
    let refused = drain.drain(
        &mut source,
        |_, event| {
            seen.push(event);
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(refused.events, 3);
    assert!(refused.closed);
    assert!(refused.budget_exceeded);
    assert_eq!(
        refused.budget_refusal,
        Some(PayloadBudgetRefusal {
            scope: PayloadBudgetScope::HostTotal,
            limit_bytes: 7
        })
    );
    assert_eq!(
        seen,
        vec![
            text("ab"),
            TransportEvent::Completed { usage: None },
            text("cd")
        ],
        "the exact boundary and the zero-byte event are delivered"
    );
    assert_eq!(source.budget_reserved(), 4);
    assert_eq!(
        (
            budget.reserved_normal(),
            budget.reserved_macro(),
            budget.reserved_total()
        ),
        (4, 3, 7)
    );
    assert_eq!(backlog.load(Ordering::SeqCst), 1);
    assert_eq!(
        queued.load(Ordering::SeqCst),
        1,
        "only the final unexamined event keeps its queued bytes"
    );

    budget.release(PayloadPool::Normal, source.take_budget_reserved());
    assert_eq!(
        (
            budget.reserved_normal(),
            budget.reserved_macro(),
            budget.reserved_total()
        ),
        (0, 3, 3)
    );
    budget.release(PayloadPool::Macro, 3);
    assert!(budget.is_idle());
}

#[test]
fn a_zero_payload_budget_refuses_the_first_positive_event_without_delivering_it() {
    let budget = Arc::new(HostAcceptedPayloadBudget::with_limits(0, 0, 0));
    let (sink, rx, backlog, _closed) = EventSink::new_bounded(|| {}, 8, 1024, 4096);
    let overflow = sink.overflowed();
    let queued = sink.queued_bytes();
    assert!(sink.send(text("x")));
    let mut source =
        ChannelSource::with_global_payload_budget(rx, backlog, overflow, queued, budget.clone());
    let wakes = Wakes::default();
    let mut drain = still_drain(&wakes);
    let mut delivered = 0;
    let batch = drain.drain(
        &mut source,
        |_, _| {
            delivered += 1;
            Signal::Continue
        },
        DrainLimits::UNLIMITED,
        0,
    );
    assert_eq!(batch.events, 0);
    assert_eq!(delivered, 0);
    assert!(batch.closed && batch.budget_exceeded);
    assert_eq!(
        batch.budget_refusal,
        Some(PayloadBudgetRefusal {
            scope: PayloadBudgetScope::NormalPool,
            limit_bytes: 0
        })
    );
    assert_eq!(source.budget_reserved(), 0);
    assert!(budget.is_idle());
    assert_eq!(wakes.count(), 1);
}
