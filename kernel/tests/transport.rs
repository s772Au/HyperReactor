//! Transport tests: SSE parsing, Responses mapping, request construction,
//! cancellation, lanes and archive replay. Nothing in this file opens a
//! socket; every stream comes from a fixture, a string or an in-memory
//! reader.

use hyperreactor_kernel::transport::{
    CancelToken, HttpBackend, HttpFailure, HttpRequest, HttpTransport, LaneLimits, MAPPED_EVENTS,
    MapStatus, ModelRequest, ModelTransport, ProviderConfig, PumpOptions, PumpReport,
    ResponseMapper, SseError, SseFrame, SseLimits, SseParser, StreamEnd, TransportError,
    TransportEvent, build_body, pump,
    testing::{self, ScriptedTransport, Step, archive_record_to_sse},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

const FIXTURES: &[(&str, &str)] = &[
    ("cancel", include_str!("fixtures/sse/cancel.sse")),
    ("cut", include_str!("fixtures/sse/cut.sse")),
    ("done_only", include_str!("fixtures/sse/done_only.sse")),
    ("error", include_str!("fixtures/sse/error.sse")),
    ("event_line", include_str!("fixtures/sse/event_line.sse")),
    ("failed", include_str!("fixtures/sse/failed.sse")),
    ("incomplete", include_str!("fixtures/sse/incomplete.sse")),
    ("multiline", include_str!("fixtures/sse/multiline.sse")),
    ("reasoning", include_str!("fixtures/sse/reasoning.sse")),
    ("text", include_str!("fixtures/sse/text.sse")),
    ("tool_call", include_str!("fixtures/sse/tool_call.sse")),
    (
        "tool_item_done",
        include_str!("fixtures/sse/tool_item_done.sse"),
    ),
    ("truncated", include_str!("fixtures/sse/truncated.sse")),
    ("unknown", include_str!("fixtures/sse/unknown.sse")),
    ("utf8", include_str!("fixtures/sse/utf8.sse")),
];

fn fixture(name: &str) -> &'static str {
    FIXTURES
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, bytes)| *bytes)
        .unwrap_or_else(|| panic!("unknown fixture {name}"))
}

/// Every frame of `bytes`, fed in chunks of `size` bytes.
fn frames_chunked(bytes: &[u8], size: usize) -> Vec<SseFrame> {
    let mut parser = SseParser::new();
    for chunk in bytes.chunks(size.max(1)) {
        parser.feed(chunk).expect("fixture parses");
    }
    let mut frames = Vec::new();
    while let Some(frame) = parser.next_frame() {
        frames.push(frame);
    }
    frames
}

fn frames(bytes: &[u8]) -> Vec<SseFrame> {
    frames_chunked(bytes, usize::MAX)
}

struct Mapped {
    events: Vec<TransportEvent>,
    status: Option<MapStatus>,
    counts: BTreeMap<String, u64>,
    suppressed: u64,
    unresolved: u64,
}

/// Maps frames the way the pump does: mapping stops at the first terminal
/// frame, sentinel or invalid frame.
fn map_frames(frames: &[SseFrame]) -> Mapped {
    let mut mapper = ResponseMapper::new();
    let mut events = Vec::new();
    let mut out = Vec::new();
    let mut status = None;
    for frame in frames {
        out.clear();
        status = Some(mapper.map(frame, &mut out));
        events.extend(out.drain(..));
        if matches!(
            status,
            Some(MapStatus::Terminal | MapStatus::Done | MapStatus::Invalid(_))
        ) {
            break;
        }
    }
    Mapped {
        events,
        status,
        counts: mapper.counts().clone(),
        suppressed: mapper.suppressed(),
        unresolved: mapper.unresolved(),
    }
}

fn map_bytes(bytes: &[u8]) -> Mapped {
    map_frames(&frames(bytes))
}

fn kinds(events: &[TransportEvent]) -> Vec<&'static str> {
    events.iter().map(TransportEvent::kind).collect()
}

fn texts(events: &[TransportEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            TransportEvent::TextDelta(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn usage_of(event: &TransportEvent) -> (u64, u64) {
    match event {
        TransportEvent::Completed { usage: Some(usage) } => (
            usage["input_tokens"].as_u64().unwrap(),
            usage["output_tokens"].as_u64().unwrap(),
        ),
        other => panic!("not a completion with usage: {other:?}"),
    }
}

struct ChunkReader<'a> {
    bytes: &'a [u8],
    size: usize,
    pos: usize,
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (self.bytes.len() - self.pos).min(self.size).min(buf.len());
        buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Small deterministic generator for the random split test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

struct RandomReader<'a> {
    bytes: &'a [u8],
    rng: Rng,
    pos: usize,
}

impl Read for RandomReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = 1 + (self.rng.next() % 64) as usize;
        let n = (self.bytes.len() - self.pos).min(size).min(buf.len());
        buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn pump_reader(reader: &mut impl Read) -> (Vec<TransportEvent>, PumpReport) {
    let (tx, rx) = mpsc::channel();
    let report = pump(
        reader,
        &CancelToken::new(),
        &PumpOptions::default(),
        |event| tx.send(event).is_ok(),
    );
    // The closure only borrowed the sender; it must be gone before the
    // receiver is drained to the end.
    drop(tx);
    (rx.into_iter().collect(), report)
}

/// Runs the pump over an in-memory reader that hands out `size` bytes per read.
fn pump_chunked(bytes: &[u8], size: usize) -> (Vec<TransportEvent>, PumpReport) {
    pump_reader(&mut ChunkReader {
        bytes,
        size,
        pos: 0,
    })
}

fn run_pump(bytes: &[u8]) -> (Vec<TransportEvent>, PumpReport) {
    pump_chunked(bytes, usize::MAX)
}

// ---------------------------------------------------------------------------
// SSE parsing and Responses mapping
// ---------------------------------------------------------------------------

#[test]
fn text_stream_yields_deltas_and_completion() {
    let frames = frames(fixture("text").as_bytes());
    let names: Vec<&str> = frames.iter().map(|frame| frame.event.as_str()).collect();
    assert_eq!(
        names,
        [
            "response.created",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.output_item.done",
            "response.completed",
            "message",
        ]
    );
    // Every frame names its event twice: once in the `event:` line and once
    // in the payload, except the sentinel which has no payload type.
    for frame in &frames[..9] {
        let payload: Value = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(payload["type"], frame.event);
    }
    assert_eq!(frames[9].data, "[DONE]");

    let mapped = map_frames(&frames);
    assert_eq!(
        kinds(&mapped.events),
        [
            "Other",
            "ItemAdded",
            "Other",
            "TextDelta",
            "TextDelta",
            "TextDelta",
            "Other",
            "ItemDone",
            "Completed"
        ]
    );
    assert_eq!(texts(&mapped.events), ["C 1 2;", "S hello;", ""]);
    assert_eq!(usage_of(mapped.events.last().unwrap()), (77, 9));
    assert_eq!(mapped.status, Some(MapStatus::Terminal));
    assert_eq!(mapped.counts["response.output_text.delta"], 3);
}

#[test]
fn tool_call_stream_reports_the_call_once() {
    let mapped = map_bytes(fixture("tool_call").as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        [
            "ItemAdded",
            "FunctionArgsDelta",
            "FunctionArgsDelta",
            "FunctionArgsDone",
            "ItemDone",
            "Completed"
        ]
    );
    let deltas: String = mapped
        .events
        .iter()
        .filter_map(|event| match event {
            TransportEvent::FunctionArgsDelta { call_id, delta } => {
                assert_eq!(call_id, "call_1");
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(deltas, r#"{"cmd":"+"}"#);
    assert_eq!(
        mapped.events[3],
        TransportEvent::FunctionArgsDone {
            call_id: "call_1".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"+"}"#.into(),
        }
    );
    // `output_item.done` arrives after the arguments are complete: the raw
    // item is still delivered, the second completion is not.
    assert_eq!(mapped.suppressed, 1);
    assert_eq!(mapped.unresolved, 0);
}

#[test]
fn output_item_done_alone_completes_the_call() {
    let mapped = map_bytes(fixture("tool_item_done").as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        ["ItemAdded", "ItemDone", "FunctionArgsDone", "Completed"]
    );
    assert_eq!(
        mapped.events[2],
        TransportEvent::FunctionArgsDone {
            call_id: "call_3".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"list"}"#.into(),
        }
    );
    assert_eq!(mapped.suppressed, 0);
}

#[test]
fn reasoning_never_becomes_text() {
    let mapped = map_bytes(fixture("reasoning").as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        [
            "ItemAdded",
            "ReasoningDelta",
            "ReasoningDelta",
            "ReasoningDelta",
            "ItemDone",
            "TextDelta",
            "Completed"
        ]
    );
    let reasoning: String = mapped
        .events
        .iter()
        .filter_map(|event| match event {
            TransportEvent::ReasoningDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, r#"{"click":1}think"#);
    assert_eq!(texts(&mapped.events), ["done"]);
}

#[test]
fn failed_event_is_terminal() {
    let (events, report) = run_pump(fixture("failed").as_bytes());
    assert_eq!(kinds(&events), ["ItemAdded", "Failed"]);
    assert_eq!(
        events[1],
        TransportEvent::Failed {
            error: "response.failed: upstream model crashed".into()
        }
    );
    assert_eq!(
        report.end,
        StreamEnd::Failed("response.failed: upstream model crashed".into())
    );
    assert_eq!(report.counts["response.failed"], 1);
}

#[test]
fn error_event_is_terminal() {
    let (events, report) = run_pump(fixture("error").as_bytes());
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "error: too many requests".into()
        }]
    );
    assert_eq!(
        report.end,
        StreamEnd::Failed("error: too many requests".into())
    );
}

#[test]
fn incomplete_event_is_terminal() {
    let (events, report) = run_pump(fixture("incomplete").as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "Failed"]);
    assert_eq!(
        events[1],
        TransportEvent::Failed {
            error: "response.incomplete: max_output_tokens".into()
        }
    );
    assert_eq!(
        report.end,
        StreamEnd::Failed("response.incomplete: max_output_tokens".into())
    );
}

#[test]
fn stream_cut_inside_an_event_dispatches_nothing_more() {
    let (events, report) = run_pump(fixture("truncated").as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "Failed"]);
    assert_eq!(texts(&events), ["first"]);
    assert_eq!(
        events[1],
        TransportEvent::Failed {
            error: "incomplete stream: connection closed inside an event".into()
        }
    );
    assert!(report.truncated_frame);
    assert!(report.eof);
}

#[test]
fn stream_cut_between_events_is_incomplete() {
    let (events, report) = run_pump(fixture("cut").as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "Failed"]);
    assert_eq!(
        events[1],
        TransportEvent::Failed {
            error: "incomplete stream: connection closed before completion".into()
        }
    );
    assert!(!report.truncated_frame);
}

#[test]
fn multiline_data_is_joined_with_line_feeds() {
    let frames = frames(fixture("multiline").as_bytes());
    assert_eq!(frames.len(), 3);
    // Only one space after the colon belongs to the field; the second one is
    // indentation and stays in the payload.
    assert_eq!(
        frames[0].data,
        "{\"type\": \"response.output_text.delta\",\n \"item_id\": \"msg_6\",\n \"output_index\": 0,\n \"delta\": \"multi\"}"
    );
    assert!(frames[1].data.ends_with("\n}"));
    let mapped = map_frames(&frames);
    assert_eq!(kinds(&mapped.events), ["TextDelta", "Completed"]);
    assert_eq!(texts(&mapped.events), ["multi"]);
    assert_eq!(usage_of(&mapped.events[1]), (10, 4));
}

#[test]
fn unknown_events_become_other_without_interrupting() {
    let mapped = map_bytes(fixture("unknown").as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        [
            "Other",
            "Other",
            "Other",
            "Other",
            "Other",
            "Other",
            "TextDelta",
            "Completed"
        ]
    );
    let names: Vec<&str> = mapped
        .events
        .iter()
        .filter_map(|event| match event {
            TransportEvent::Other { event, .. } => Some(event.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        [
            "response.created",
            "response.in_progress",
            "response.refusal.delta",
            "tool_search_call.created",
            "ping",
            "custom"
        ]
    );
    // An unknown event whose payload is not JSON keeps its raw text.
    assert_eq!(
        mapped.events[5],
        TransportEvent::Other {
            event: "custom".into(),
            data: Value::String("not json at all".into())
        }
    );
    assert_eq!(texts(&mapped.events), ["still streaming"]);
}

#[test]
fn comments_heartbeats_and_line_endings() {
    let stream = concat!(
        ": ping\n",
        "\n",
        "event: ping\n",
        "\n",
        "id: 42\r\n",
        "retry: 500\r",
        "\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\r\n",
        "\r\n",
        "data:{\"type\":\"response.output_text.delta\",\r\n",
        "data: \"delta\":\"b\"}\r\n",
        "\r\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":null}}\n",
        "\n",
        "data: [DONE]\n",
        "\n",
    );
    let mut parser = SseParser::new();
    parser.feed(stream.as_bytes()).unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = parser.next_frame() {
        frames.push(frame);
    }
    // The sentinel is a frame like any other; the mapper, not the parser,
    // turns it into the end of the stream.
    assert_eq!(frames.len(), 4);
    // No `event:` line: the parser names the frame `message`; the mapper
    // takes the name from the payload.
    assert_eq!(frames[0].event, "message");
    assert_eq!(
        frames[0].data,
        "{\"type\":\"response.output_text.delta\",\"delta\":\"a\"}"
    );
    assert_eq!(frames[0].id.as_deref(), Some("42"));
    // Two data lines, the first without the optional space after the colon:
    // joined with one line feed.
    assert_eq!(frames[1].event, "message");
    assert_eq!(
        frames[1].data,
        "{\"type\":\"response.output_text.delta\",\n\"delta\":\"b\"}"
    );
    assert_eq!(frames[2].event, "response.completed");
    assert_eq!(frames[3].event, "message");
    assert_eq!(frames[3].data, "[DONE]");
    assert_eq!(parser.stats().comments, 1);
    assert_eq!(parser.stats().frames, 4);

    let (events, report) = run_pump(stream.as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "TextDelta", "Completed"]);
    assert_eq!(texts(&events), ["a", "b"]);
    assert_eq!(events[2], TransportEvent::Completed { usage: None });
    assert_eq!(report.end, StreamEnd::Completed);
    assert!(report.eof);
}

#[test]
fn utf8_characters_survive_every_chunk_size() {
    let bytes = fixture("utf8").as_bytes();
    let expected = frames(bytes);
    for size in 1..=9 {
        assert_eq!(frames_chunked(bytes, size), expected, "chunk size {size}");
    }
    let (events, _) = pump_chunked(bytes, 1);
    assert_eq!(texts(&events), ["点击", "🙂好", "é"]);
    assert_eq!(
        kinds(&events),
        ["TextDelta", "TextDelta", "TextDelta", "Completed"]
    );
}

#[test]
fn sentinel_without_completion_is_incomplete() {
    let (events, report) = run_pump(fixture("done_only").as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "Failed"]);
    assert_eq!(
        events[1],
        TransportEvent::Failed {
            error: "incomplete stream: [DONE] before a completion event".into()
        }
    );
    assert_eq!(report.counts["[DONE]"], 1);
}

#[test]
fn sentinel_after_completion_ends_the_stream() {
    let (events, report) = run_pump(b"data: {\"type\":\"response.completed\"}\n\ndata: [DONE]\n\n");
    assert_eq!(events, [TransportEvent::Completed { usage: None }]);
    assert_eq!(report.end, StreamEnd::Completed);
    assert!(report.eof);
}

#[test]
fn event_line_names_the_event_when_the_payload_does_not() {
    let mapped = map_bytes(fixture("event_line").as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        ["TextDelta", "TextDelta", "Completed"]
    );
    assert_eq!(
        texts(&mapped.events),
        ["named by the event line", "named by the payload"]
    );
}

#[test]
fn byte_order_mark_is_ignored() {
    let stream = b"\xEF\xBB\xBFdata: {\"type\":\"response.completed\"}\n\n";
    let frames = frames(stream);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event, "message");
    assert_eq!(frames[0].data, "{\"type\":\"response.completed\"}");
}

#[test]
fn framing_limits_and_invalid_utf8_are_errors() {
    let limits = SseLimits {
        max_line_bytes: 16,
        max_data_bytes: 8,
    };
    let mut parser = SseParser::with_limits(limits);
    assert_eq!(
        parser.feed(b"data: 0123456789abcdefghij\n\n"),
        Err(SseError::LineTooLong { limit: 16 })
    );
    let mut parser = SseParser::with_limits(limits);
    assert_eq!(
        parser.feed(b"data: 0123456789\n\n"),
        Err(SseError::DataTooLarge { limit: 8 })
    );
    let mut parser = SseParser::new();
    assert_eq!(
        parser.feed(b"data: \xFF\xFE\n\n"),
        Err(SseError::InvalidUtf8)
    );
    // A lone CR at the very end already ended its line.
    let mut parser = SseParser::new();
    parser.feed(b"data: x\r").unwrap();
    assert!(parser.next_frame().is_none());
    assert!(parser.has_pending());
    // The line feed after the carriage return belongs to that line; the
    // second one is the empty line that dispatches the frame.
    parser.feed(b"\n\n").unwrap();
    assert!(!parser.has_pending());
    assert_eq!(
        parser.next_frame().map(|frame| frame.data),
        Some("x".to_owned())
    );
}

#[test]
fn unparseable_payload_of_a_known_event_fails_the_stream() {
    for stream in [
        "data: {oops\n\n",
        "event: response.output_text.delta\ndata: {oops\n\n",
        "data: {\"type\":\"response.output_text.delta\"}\n\n",
        "data: {\"type\":\"response.output_item.added\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":1}\n\n",
    ] {
        let (events, report) = run_pump(stream.as_bytes());
        assert_eq!(kinds(&events), ["Failed"], "{stream}");
        assert!(
            matches!(&report.end, StreamEnd::Failed(error) if error.starts_with("invalid event: "))
        );
    }
}

#[test]
fn argument_events_without_a_call_id_stay_visible_as_other() {
    let stream = concat!(
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_x\",\"delta\":\"{\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_x\",\"call_id\":\"call_9\",\"delta\":\"}\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_x\",\"name\":\"tg\",\"arguments\":\"{}\"}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
    );
    let mapped = map_bytes(stream.as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        [
            "Other",
            "FunctionArgsDelta",
            "FunctionArgsDone",
            "Completed"
        ]
    );
    assert_eq!(
        mapped.events[1],
        TransportEvent::FunctionArgsDelta {
            call_id: "call_9".into(),
            delta: "}".into()
        }
    );
    assert_eq!(
        mapped.events[2],
        TransportEvent::FunctionArgsDone {
            call_id: "call_9".into(),
            name: "tg".into(),
            arguments: "{}".into(),
        }
    );
    assert_eq!(mapped.unresolved, 1);
}

#[test]
fn repeated_argument_completion_is_reported_once() {
    let added = "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_y\",\"type\":\"function_call\",\"call_id\":\"call_y\",\"name\":\"tg\",\"arguments\":\"\"}}\n\n";
    let done = "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_y\",\"output_index\":0,\"name\":\"tg\",\"arguments\":\"{}\"}\n\n";
    let stream = format!("{added}{done}{done}{done}");
    let mapped = map_bytes(stream.as_bytes());
    assert_eq!(kinds(&mapped.events), ["ItemAdded", "FunctionArgsDone"]);
    assert_eq!(mapped.suppressed, 2);
}

#[test]
fn a_cancellation_is_not_an_upstream_failure() {
    assert_eq!(TransportEvent::Cancelled.kind(), "Cancelled");
    assert!(TransportEvent::Cancelled.is_cancelled());
    assert!(TransportEvent::Cancelled.is_terminal());
    // An upstream error that happens to say "cancelled" stays a failure.
    let mapped = map_bytes(b"data: {\"type\":\"error\",\"message\":\"cancelled\"}\n\n");
    assert_eq!(
        mapped.events,
        [TransportEvent::Failed {
            error: "error: cancelled".into()
        }]
    );
    assert!(!mapped.events[0].is_cancelled());
    // A cancelled pump ends with the event, not with a failure.
    let cancel = CancelToken::new();
    cancel.cancel();
    let (tx, rx) = mpsc::channel();
    let report = pump(
        &mut &b"data: {}\n\n"[..],
        &cancel,
        &PumpOptions::default(),
        |event| tx.send(event).is_ok(),
    );
    drop(tx);
    assert_eq!(
        rx.into_iter().collect::<Vec<_>>(),
        [TransportEvent::Cancelled]
    );
    assert_eq!(report.end, StreamEnd::Cancelled);
}

#[test]
fn calls_that_share_an_output_index_stay_separate() {
    let stream = concat!(
        // Two function calls, both at output index 0.
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"tg\",\"arguments\":\"\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_b\",\"type\":\"function_call\",\"call_id\":\"call_b\",\"name\":\"tg\",\"arguments\":\"\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"output_index\":0,\"delta\":\"{\\\"cmd\\\":\\\"+\\\"}\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_b\",\"output_index\":0,\"delta\":\"{\\\"cmd\\\":\\\"list\\\"}\"}\n\n",
        // An event that carries only the shared index cannot say which call
        // it belongs to.
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"?\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_a\",\"output_index\":0,\"arguments\":\"{\\\"cmd\\\":\\\"+\\\"}\"}\n\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_b\",\"output_index\":0,\"arguments\":\"{\\\"cmd\\\":\\\"list\\\"}\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"tg\",\"arguments\":\"{\\\"cmd\\\":\\\"+\\\"}\"}}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_b\",\"type\":\"function_call\",\"call_id\":\"call_b\",\"name\":\"tg\",\"arguments\":\"{\\\"cmd\\\":\\\"list\\\"}\"}}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
    );
    let mapped = map_bytes(stream.as_bytes());
    assert_eq!(
        kinds(&mapped.events),
        [
            "ItemAdded",
            "ItemAdded",
            "FunctionArgsDelta",
            "FunctionArgsDelta",
            "Other",
            "FunctionArgsDone",
            "FunctionArgsDone",
            "ItemDone",
            "ItemDone",
            "Completed"
        ]
    );
    let done: Vec<(String, String)> = mapped
        .events
        .iter()
        .filter_map(|event| match event {
            TransportEvent::FunctionArgsDone {
                call_id, arguments, ..
            } => Some((call_id.clone(), arguments.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        done,
        [
            ("call_a".to_owned(), r#"{"cmd":"+"}"#.to_owned()),
            ("call_b".to_owned(), r#"{"cmd":"list"}"#.to_owned())
        ]
    );
    assert_eq!(mapped.suppressed, 2);
    assert_eq!(mapped.unresolved, 1);

    // An event that names its call needs neither item nor index.
    let by_call = map_bytes(
        b"data: {\"type\":\"response.function_call_arguments.done\",\"call_id\":\"call_z\",\"name\":\"tg\",\"arguments\":\"{}\"}\n\n",
    );
    assert_eq!(
        by_call.events,
        [TransportEvent::FunctionArgsDone {
            call_id: "call_z".into(),
            name: "tg".into(),
            arguments: "{}".into()
        }]
    );
}

#[test]
fn a_function_call_item_that_cannot_complete_fails_explicitly() {
    let item = |call_id: &str, name: &str, arguments: &str| {
        format!(
            "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"id\":\"fc_x\",\"type\":\"function_call\",\"call_id\":\"{call_id}\",\"name\":\"{name}\",\"arguments\":{arguments}}}}}\n\n"
        )
    };
    let cases = [
        (
            item("call_x", "tg", "{\"cmd\":\"+\"}"),
            "output_item.done: function_call arguments is not a string",
        ),
        (
            item("call_x", "tg", "null"),
            "output_item.done: function_call arguments is not a string",
        ),
        (
            item("", "tg", "\"{}\""),
            "output_item.done: function_call item has no call_id",
        ),
        (
            item("call_x", "", "\"{}\""),
            "output_item.done: function_call item has no name",
        ),
    ];
    for (frame, reason) in cases {
        let (events, report) = run_pump(frame.as_bytes());
        // The raw item is still delivered; the stream then fails instead of
        // leaving the host waiting for a completion that never comes.
        assert_eq!(kinds(&events), ["ItemDone", "Failed"], "{frame}");
        assert_eq!(
            events[1],
            TransportEvent::Failed {
                error: format!("invalid event: {reason}")
            },
            "{frame}"
        );
        assert_eq!(
            report.end,
            StreamEnd::Failed(format!("invalid event: {reason}"))
        );
    }
}

#[test]
fn events_after_completion_are_ignored() {
    let stream = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"before\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"after\"}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
        "data: [DONE]\n\n",
    );
    let (events, report) = run_pump(stream.as_bytes());
    assert_eq!(kinds(&events), ["TextDelta", "Completed"]);
    assert_eq!(texts(&events), ["before"]);
    assert_eq!(report.end, StreamEnd::Completed);
    assert!(report.eof);
    // The late events were parsed with the chunk that carried the
    // completion and were never mapped.
    assert_eq!(report.frames, 5);
    assert_eq!(report.counts["response.output_text.delta"], 1);
    assert_eq!(report.counts["response.completed"], 1);
}

#[test]
fn completion_with_another_status_is_a_failure() {
    let (events, _) = run_pump(
        b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"incomplete\"}}\n\n",
    );
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "response.completed carries status incomplete".into()
        }]
    );
}

#[test]
fn stream_size_and_drain_limits_are_enforced() {
    let options = PumpOptions {
        max_stream_bytes: 100,
        ..PumpOptions::default()
    };
    let (tx, rx) = mpsc::channel();
    let report = pump(
        &mut fixture("cancel").as_bytes(),
        &CancelToken::new(),
        &options,
        |event| tx.send(event).is_ok(),
    );
    drop(tx);
    assert_eq!(
        rx.into_iter().collect::<Vec<_>>(),
        [TransportEvent::Failed {
            error: "stream too large".into()
        }]
    );
    assert_eq!(report.end, StreamEnd::Failed("stream too large".into()));

    // A completed stream followed by more bytes than the drain limit: the
    // terminal event stands, the pump simply stops reading.
    let mut stream = b"data: {\"type\":\"response.completed\"}\n\n".to_vec();
    stream.extend(std::iter::repeat_n(b'#', 4096));
    let options = PumpOptions {
        drain_limit: 128,
        read_chunk: 64,
        ..PumpOptions::default()
    };
    let (tx, rx) = mpsc::channel();
    let report = pump(&mut &stream[..], &CancelToken::new(), &options, |event| {
        tx.send(event).is_ok()
    });
    drop(tx);
    assert_eq!(
        rx.into_iter().collect::<Vec<_>>(),
        [TransportEvent::Completed { usage: None }]
    );
    assert_eq!(report.end, StreamEnd::Completed);
    assert!(!report.eof);
    assert!(report.drained <= 192);
}

#[test]
fn post_terminal_drain_does_not_reuse_the_stream_size_limit() {
    let mut stream = b"data: {\"type\":\"response.completed\"}\n\n".to_vec();
    stream.extend(std::iter::repeat_n(b'#', 128));
    let options = PumpOptions {
        max_stream_bytes: 64,
        drain_limit: 128,
        read_chunk: 64,
        ..PumpOptions::default()
    };
    let (tx, rx) = mpsc::channel();
    let report = pump(&mut &stream[..], &CancelToken::new(), &options, |event| {
        tx.send(event).is_ok()
    });
    drop(tx);
    assert_eq!(rx.into_iter().collect::<Vec<_>>(), [TransportEvent::Completed { usage: None }]);
    assert_eq!(report.end, StreamEnd::Completed);
    assert!(report.eof, "the completed body was fully drained");
    // The first read also carried 27 post-terminal bytes before the pump
    // observed the terminal frame, so `drained` counts the remaining 101.
    assert_eq!(report.drained, 101);
}

#[test]
fn read_errors_and_timeouts_end_the_stream() {
    struct Failing(Option<io::ErrorKind>, bool);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.1 {
                self.1 = false;
                buf[..4].copy_from_slice(b"data");
                return Ok(4);
            }
            Err(io::Error::new(self.0.expect("one failure"), "fake"))
        }
    }
    let (events, report) = pump_reader(&mut Failing(Some(io::ErrorKind::ConnectionReset), true));
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "connection interrupted (ConnectionReset)".into()
        }]
    );
    assert!(matches!(report.end, StreamEnd::Failed(_)));

    let (events, _) = pump_reader(&mut Failing(Some(io::ErrorKind::TimedOut), true));
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "read timeout".into()
        }]
    );

    let (events, report) = pump_reader(&mut Failing(Some(io::ErrorKind::Other), true));
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "connection interrupted (Other: fake)".into()
        }]
    );
    assert_eq!(
        report.end,
        StreamEnd::Failed("connection interrupted (Other: fake)".into())
    );

    // A retried interrupt does not end the stream: the reader then reports
    // end of file and the pump reports the incomplete stream.
    struct Interrupting(usize);
    impl Read for Interrupting {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0 += 1;
            if self.0 == 1 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "fake"));
            }
            Ok(0)
        }
    }
    let (events, _) = pump_reader(&mut Interrupting(0));
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "incomplete stream: connection closed before completion".into()
        }]
    );
}

// ---------------------------------------------------------------------------
// Chunk boundaries
// ---------------------------------------------------------------------------

#[test]
fn every_fixture_parses_one_byte_at_a_time() {
    for (name, bytes) in FIXTURES {
        assert_eq!(
            frames_chunked(bytes.as_bytes(), 1),
            frames(bytes.as_bytes()),
            "{name}"
        );
        let (events, report) = pump_chunked(bytes.as_bytes(), 1);
        let (whole, whole_report) = run_pump(bytes.as_bytes());
        assert_eq!(events, whole, "{name}");
        assert_eq!(report.end, whole_report.end, "{name}");
        assert_eq!(
            report.truncated_frame, whole_report.truncated_frame,
            "{name}"
        );
    }
}

#[test]
fn every_fixture_parses_in_seven_byte_chunks() {
    for (name, bytes) in FIXTURES {
        assert_eq!(
            frames_chunked(bytes.as_bytes(), 7),
            frames(bytes.as_bytes()),
            "{name}"
        );
        let (events, _) = pump_chunked(bytes.as_bytes(), 7);
        let (whole, _) = run_pump(bytes.as_bytes());
        assert_eq!(events, whole, "{name}");
    }
}

#[test]
fn every_fixture_parses_in_random_chunks() {
    for (name, bytes) in FIXTURES {
        let expected = frames(bytes.as_bytes());
        for seed in [0x9E37_79B9_7F4A_7C15u64, 42, 7] {
            let mut reader = RandomReader {
                bytes: bytes.as_bytes(),
                rng: Rng(seed),
                pos: 0,
            };
            let mut parser = SseParser::new();
            let mut buf = [0u8; 4096];
            let mut got = Vec::new();
            loop {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                parser.feed(&buf[..n]).unwrap();
                while let Some(frame) = parser.next_frame() {
                    got.push(frame);
                }
            }
            assert_eq!(got, expected, "{name} seed {seed}");
        }
    }
}

#[test]
fn utf8_fixture_parses_at_every_split_point() {
    let bytes = fixture("utf8").as_bytes();
    let expected = frames(bytes);
    for split in 1..bytes.len() {
        let mut parser = SseParser::new();
        parser.feed(&bytes[..split]).unwrap();
        parser.feed(&bytes[split..]).unwrap();
        let mut got = Vec::new();
        while let Some(frame) = parser.next_frame() {
            got.push(frame);
        }
        assert_eq!(got, expected, "split at {split}");
    }
}

// ---------------------------------------------------------------------------
// Request construction
// ---------------------------------------------------------------------------

fn test_provider() -> ProviderConfig {
    // The fake backend ignores the endpoint, so it is not a URL at all.
    ProviderConfig {
        name: "test".into(),
        endpoint: "responses-endpoint".into(),
        ..ProviderConfig::deepseek_official()
    }
}

fn full_request() -> ModelRequest {
    full_request_for("test")
}

fn full_request_for(provider: &str) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        provider: provider.into(),
        input: vec![json!({"role": "user", "content": [{"type": "input_text", "text": "ask"}]})],
        tools: Some(vec![json!({"type": "function", "name": "tg"})]),
        tool_choice: Some("required".into()),
        effort: Some("low".into()),
        max_output: Some(512),
        instructions: None,
        stream: true,
    }
}

#[test]
fn request_body_carries_the_documented_fields() {
    let body = build_body(&test_provider(), &full_request()).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "test-model",
            "stream": true,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "ask"}]}],
            "tools": [{"type": "function", "name": "tg"}],
            "tool_choice": "required",
            "reasoning": {"effort": "low"},
            "max_output_tokens": 512,
        })
    );
    let minimal = build_body(
        &test_provider(),
        &ModelRequest::text("test-model", "test", "hi"),
    )
    .unwrap();
    assert_eq!(
        minimal,
        json!({
            "model": "test-model",
            "stream": true,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        })
    );
}

#[test]
fn amr_eco_keeps_its_version_effort_and_response_shape() {
    let gateway = ProviderConfig::opendesign_amr();
    let mut request = full_request_for(&gateway.name);
    request.model = "deepseek-v4.1-flash-eco-1214".into();
    request.max_output = Some(384_000);
    for effort in ["none", "low", "medium", "high", "xhigh", "max"] {
        request.effort = Some(effort.into());
        let body = build_body(&gateway, &request).unwrap();
        assert_eq!(body["model"], request.model);
        assert_eq!(body["reasoning"]["effort"], effort);
        assert_eq!(body["max_output_tokens"], 384_000);
        assert_eq!(body["stream"], true);
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    }
    request.effort = Some("other".into());
    assert!(matches!(build_body(&gateway, &request), Err(TransportError::EffortNotAllowed { .. })));
    request.effort = Some("medium".into());
    request.model = "deepseek-v4.1-flash".into();
    assert!(matches!(build_body(&gateway, &request), Err(TransportError::EffortNotAllowed { .. })));
    request.model = "deepseek-v4.1-flash-eco-1215".into();
    assert!(matches!(build_body(&gateway, &request), Err(TransportError::ModelNotAllowed { .. })));
}

#[test]
fn provider_differences_are_configuration() {
    let mut gateway = ProviderConfig::opendesign_amr();
    gateway.endpoint = "gateway-endpoint".into();
    let mut request = full_request_for(&gateway.name);
    request.model = "minimax-m4".into();
    let body = build_body(&gateway, &request).unwrap();
    // The gateway path never sent tools.
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert_eq!(body["reasoning"], json!({"effort": "low"}));

    request.model = "unknown-model".into();
    assert_eq!(
        build_body(&gateway, &request),
        Err(TransportError::ModelNotAllowed {
            model: "unknown-model".into(),
            provider: "opendesign-amr".into()
        })
    );
    request.model = "minimax-m4".into();
    request.effort = Some("none".into());
    assert_eq!(
        build_body(&gateway, &request),
        Err(TransportError::EffortNotAllowed {
            model: "minimax-m4".into(),
            effort: "none".into()
        })
    );
    request.effort = Some("xhigh".into());
    assert!(build_body(&gateway, &request).is_ok());
    // The official preset has no allowlist.
    let official = ProviderConfig::deepseek_official();
    assert!(build_body(&official, &full_request_for(&official.name)).is_ok());
    let amr = ProviderConfig::opendesign_amr();
    assert!(official.accept_event_stream && !amr.accept_event_stream);
    assert!(official.send_tools && !amr.send_tools);
    assert!(official.models.is_none() && amr.models.is_some());
    assert!(official.endpoint.ends_with("/responses") && amr.endpoint.ends_with("/v1/responses"));
}

#[test]
fn requests_outside_the_contract_are_refused() {
    let provider = test_provider();
    let mut request = full_request();
    request.provider = "elsewhere".into();
    assert_eq!(
        build_body(&provider, &request),
        Err(TransportError::UnknownProvider {
            requested: "elsewhere".into(),
            available: "test".into()
        })
    );
    let mut request = full_request();
    request.stream = false;
    assert!(matches!(
        build_body(&provider, &request),
        Err(TransportError::Unsupported(_))
    ));
    let capped = ProviderConfig {
        max_output_tokens: Some(256),
        ..test_provider()
    };
    assert_eq!(
        build_body(&capped, &full_request()),
        Err(TransportError::OutputLimit {
            requested: 512,
            limit: 256
        })
    );
}

#[test]
fn sends_tools_reports_the_real_transport_policy_and_unknown_as_none() {
    use hyperreactor_kernel::transport::{ModelCapabilities, ModelRoute, ModelRouter};

    struct UnknownPolicy;
    impl ModelTransport for UnknownPolicy {
        fn stream_into(
            &self,
            _req: ModelRequest,
            _cancel: CancelToken,
            _sink: hyperreactor_kernel::transport::EventSink,
        ) {
        }
    }

    // A custom transport that does not override the method inherits the
    // conservative default: its tool-forwarding policy is unknown, not true.
    assert_eq!(UnknownPolicy.sends_tools("test", "test-model"), None);

    for send_tools in [true, false] {
        let provider = ProviderConfig { send_tools, ..test_provider() };
        let (http, _shared) = fake_for(
            provider.clone(),
            Behavior::Body(Vec::new()),
            LaneLimits::default(),
        );
        // HTTP answers from the provider config its worker really serializes.
        assert_eq!(http.sends_tools("test", "test-model"), Some(send_tools));
        assert_eq!(http.sends_tools("elsewhere", "test-model"), None);

        // The scripted double records the ModelRequest as given: its wire has tools.
        let scripted = ScriptedTransport::new(Vec::new());
        assert_eq!(scripted.sends_tools("any-provider", "any-model"), Some(true));

        // A router asks the transport on the selected route; the routing
        // provider config cannot declare a policy for an unknown transport.
        let http = Arc::new(http);
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider,
            ModelCapabilities::default(),
            http.clone(),
        )]);
        assert_eq!(router.sends_tools("test", "test-model"), Some(send_tools));
        assert_eq!(router.sends_tools("elsewhere", "test-model"), None);

        let unknown: Arc<dyn ModelTransport + Send + Sync> = Arc::new(UnknownPolicy);
        let unknown_route = ModelRouter::new(vec![ModelRoute::new(
            test_provider(),
            ModelCapabilities::default(),
            unknown,
        )]);
        assert_eq!(
            unknown_route.sends_tools("test", "test-model"),
            None,
            "a route whose transport does not declare a policy stays unknown"
        );
    }
}

// ---------------------------------------------------------------------------
// Lanes, cancellation and the credential
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn wait_or(&self, flag: &AtomicBool) {
        let mut open = self.open.lock().unwrap();
        while !*open && !flag.load(Ordering::Acquire) {
            open = self
                .changed
                .wait_timeout(open, Duration::from_millis(1))
                .unwrap()
                .0;
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

#[derive(Clone)]
enum Behavior {
    Body(Vec<u8>),
    /// The body, then silence until the gate opens or the lane is interrupted.
    BodyThenGate(Vec<u8>, Arc<Gate>),
    /// The first request of the transport stalls after `first`; every later
    /// request gets `then` and ends.
    FirstStall {
        first: Vec<u8>,
        then: Vec<u8>,
        gate: Arc<Gate>,
    },
    /// The body, then a read error.
    BodyThenError(Vec<u8>, io::ErrorKind),
    /// `open` blocks until the gate opens or the lane is interrupted, then
    /// fails, as a connection attempt that was shut down does.
    OpenThenError(Arc<Gate>, HttpFailure),
    /// Every `open` gets its own gate and blocks at the end of its body
    /// until that gate opens or the lane is interrupted. The n-th open
    /// serves `bodies[n]`, the last body repeating.
    StallEachOpen {
        bodies: Vec<Vec<u8>>,
    },
    OpenError(HttpFailure),
}

#[derive(Default)]
struct Shared {
    opens: AtomicUsize,
    requests: Mutex<Vec<(usize, HttpRequest)>>,
    /// Backend id and interrupt flag of every `open`, recorded together.
    /// Two separate lists could be interleaved by concurrent opens, and a
    /// flag would then be paired with another backend's request.
    opened: Mutex<Vec<(usize, Arc<AtomicBool>)>>,
    gates: Mutex<Vec<Arc<Gate>>>,
    /// One-shot actions run inside a backend's `interrupt`, by backend id.
    actions: Mutex<Vec<(usize, Option<Box<dyn FnOnce() + Send>>)>>,
    handed: Mutex<Option<Receiver<TransportEvent>>>,
    /// Signals from the fake backends: `connecting` when `open` starts,
    /// `blocked` before a read waits, `released` after that read returns.
    state_tx: Mutex<Option<mpsc::Sender<&'static str>>>,
    state_rx: Mutex<Option<mpsc::Receiver<&'static str>>>,
}

impl Shared {
    fn requests(&self) -> Vec<(usize, HttpRequest)> {
        self.requests.lock().unwrap().clone()
    }

    fn lane_ids(&self) -> Vec<usize> {
        self.requests().into_iter().map(|(id, _)| id).collect()
    }

    /// Backend ids whose lane was ever interrupted, sorted, no repeats.
    fn shut_down(&self) -> Vec<usize> {
        let mut ids: Vec<usize> = self
            .opened
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, flag)| flag.load(Ordering::Acquire))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn release_all(&self) {
        for gate in self.gates.lock().unwrap().iter() {
            gate.open();
        }
    }

    /// The gate of the n-th `open`.
    fn gate(&self, open: usize) -> Arc<Gate> {
        self.gates.lock().unwrap()[open].clone()
    }

    /// Whether the lane that served the n-th `open` was ever interrupted.
    fn flag(&self, open: usize) -> bool {
        self.opened.lock().unwrap()[open].1.load(Ordering::Acquire)
    }

    /// Runs `action` inside the next `interrupt` of backend `id`.
    fn on_interrupt(&self, id: usize, action: impl FnOnce() + Send + 'static) {
        self.actions
            .lock()
            .unwrap()
            .push((id, Some(Box::new(action))));
    }

    fn hand(&self, rx: Receiver<TransportEvent>) {
        *self.handed.lock().unwrap() = Some(rx);
    }

    fn take_handed(&self) -> Receiver<TransportEvent> {
        self.handed.lock().unwrap().take().expect("a handed stream")
    }

    fn signal(&self, what: &'static str) {
        if let Some(tx) = self.state_tx.lock().unwrap().as_ref() {
            let _ = tx.send(what);
        }
    }

    /// The receiving end of the backend signals, once per transport.
    fn state(&self) -> mpsc::Receiver<&'static str> {
        self.state_rx
            .lock()
            .unwrap()
            .take()
            .expect("state receiver")
    }
}

struct FakeReader {
    body: Arc<[u8]>,
    pos: usize,
    gate: Option<Arc<Gate>>,
    fail: Option<io::ErrorKind>,
    interrupted: Arc<AtomicBool>,
    state: Option<mpsc::Sender<&'static str>>,
}

impl Read for FakeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.body.len() {
            let n = (self.body.len() - self.pos).min(buf.len()).min(64);
            buf[..n].copy_from_slice(&self.body[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        if let Some(kind) = self.fail {
            return Err(io::Error::new(kind, "fake reader"));
        }
        if let Some(gate) = &self.gate {
            // A socket read that is already blocked returns when the
            // backend interrupts the connection; the lane's flag models
            // that interrupt. Nothing else reaches into a blocked read.
            if let Some(state) = &self.state {
                let _ = state.send("blocked");
            }
            gate.wait_or(&self.interrupted);
            if let Some(state) = &self.state {
                let _ = state.send("released");
            }
        }
        if self.interrupted.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "interrupted",
            ));
        }
        Ok(0)
    }
}

struct FakeBackend {
    id: usize,
    behavior: Behavior,
    interrupted: Arc<AtomicBool>,
    shared: Arc<Shared>,
}

impl HttpBackend for FakeBackend {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let open = self.shared.opens.fetch_add(1, Ordering::SeqCst);
        self.shared.signal("connecting");
        self.shared
            .requests
            .lock()
            .unwrap()
            .push((self.id, request.clone()));
        self.shared
            .opened
            .lock()
            .unwrap()
            .push((self.id, self.interrupted.clone()));
        let (body, gate, fail) = match &self.behavior {
            Behavior::Body(body) => (body.clone(), None, None),
            Behavior::BodyThenGate(body, gate) => (body.clone(), Some(gate.clone()), None),
            Behavior::FirstStall { first, then, gate } => (
                if open == 0 { first } else { then }.clone(),
                if open == 0 { Some(gate.clone()) } else { None },
                None,
            ),
            Behavior::BodyThenError(body, kind) => (body.clone(), None, Some(*kind)),
            Behavior::OpenThenError(gate, failure) => {
                gate.wait_or(&self.interrupted);
                return Err(failure.clone());
            }
            Behavior::StallEachOpen { bodies } => {
                let gate = Arc::new(Gate::default());
                self.shared.gates.lock().unwrap().push(gate.clone());
                (bodies[open.min(bodies.len() - 1)].clone(), Some(gate), None)
            }
            Behavior::OpenError(failure) => return Err(failure.clone()),
        };
        Ok(Box::new(FakeReader {
            body: body.into(),
            pos: 0,
            gate,
            fail,
            interrupted: self.interrupted.clone(),
            state: self.shared.state_tx.lock().unwrap().clone(),
        }))
    }

    fn interrupt(&self) {
        self.interrupted.store(true, Ordering::Release);
        if let Behavior::BodyThenGate(_, gate)
        | Behavior::FirstStall { gate, .. }
        | Behavior::OpenThenError(gate, _) = &self.behavior
        {
            gate.open();
        }
        let action = self
            .shared
            .actions
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(id, action)| *id == self.id && action.is_some())
            .and_then(|(_, action)| action.take());
        if let Some(action) = action {
            action();
        }
    }
}

const KEY: &str = "sk-test-secret-0123456789";

fn fake_transport(behavior: Behavior) -> (HttpTransport, Arc<Shared>) {
    fake_transport_with_limits(behavior, LaneLimits::default())
}

fn fake_transport_with_limits(
    behavior: Behavior,
    limits: LaneLimits,
) -> (HttpTransport, Arc<Shared>) {
    fake_for(test_provider(), behavior, limits)
}

fn fake_for(
    provider: ProviderConfig,
    behavior: Behavior,
    limits: LaneLimits,
) -> (HttpTransport, Arc<Shared>) {
    let shared = Arc::new(Shared::default());
    let (state_tx, state_rx) = mpsc::channel();
    *shared.state_tx.lock().unwrap() = Some(state_tx);
    *shared.state_rx.lock().unwrap() = Some(state_rx);
    if let Behavior::BodyThenGate(_, gate)
    | Behavior::FirstStall { gate, .. }
    | Behavior::OpenThenError(gate, _) = &behavior
    {
        shared.gates.lock().unwrap().push(gate.clone());
    }
    let make = {
        let shared = shared.clone();
        let next = AtomicUsize::new(0);
        Arc::new(move || {
            let id = next.fetch_add(1, Ordering::SeqCst);
            Box::new(FakeBackend {
                id,
                behavior: behavior.clone(),
                interrupted: Arc::new(AtomicBool::new(false)),
                shared: shared.clone(),
            }) as Box<dyn HttpBackend>
        })
    };
    (
        HttpTransport::with_backend(provider, KEY, make).with_lane_limits(limits),
        shared,
    )
}

fn request() -> ModelRequest {
    ModelRequest::text("test-model", "test", "hello")
}

#[test]
fn http_bytes_preserve_the_old_map_order_and_provider_policy() {
    for send_tools in [true, false] {
        let provider = ProviderConfig { send_tools, ..test_provider() };
        let (transport, shared) = fake_for(
            provider.clone(),
            Behavior::Body(fixture("text").as_bytes().to_vec()),
            LaneLimits::default(),
        );
        let mut rich = full_request();
        if !send_tools {
            rich.tool_choice = Some("none".into());
        }
        rich.instructions = Some("中文\n\"quoted\"".into());
        rich.input.push(json!({"type":"input_image", "image_url":"data:image/jpeg;base64,YQ=="}));
        let mut empty_tools = request();
        empty_tools.tools = Some(vec![]);
        for (i, req) in [request(), rich, empty_tools].into_iter().enumerate() {
            let mut expected = json!({"input":req.input, "model":"test-model", "stream":true});
            if i == 1 {
                expected["instructions"] = json!("中文\n\"quoted\"");
                expected["max_output_tokens"] = json!(512);
                expected["reasoning"] = json!({"effort":"low"});
                if send_tools {
                    expected["tool_choice"] = json!("required");
                    expected["tools"] = json!([{"type":"function","name":"tg"}]);
                }
            } else if i == 2 && send_tools {
                expected["tools"] = json!([]);
            }
            assert_eq!(build_body(&provider, &req).unwrap(), expected);
            transport.check_request(&req).unwrap();
            let events = testing::collect(transport.stream(req, CancelToken::new()));
            assert!(matches!(events.last(), Some(TransportEvent::Completed { .. })));
            assert_eq!(shared.requests()[i].1.body.as_str(), expected.to_string());
        }
    }
}

#[test]
fn router_and_http_each_reject_bad_requests_even_if_preflight_is_skipped() {
    use hyperreactor_kernel::transport::{ModelCapabilities, ModelRoute, ModelRouter};
    let (http, shared) = fake_transport(Behavior::Body(vec![]));
    let http = Arc::new(http);
    let capped = ProviderConfig { max_output_tokens: Some(1), ..test_provider() };
    let router = ModelRouter::new(vec![ModelRoute::new(
        capped, ModelCapabilities::default(), http.clone(),
    )]);
    let mut non_streaming = request();
    non_streaming.stream = false;
    for (transport, req) in [
        (&router as &dyn ModelTransport, full_request()),
        (http.as_ref() as &dyn ModelTransport, non_streaming),
    ] {
        let error = transport.check_request(&req).unwrap_err();
        let token = CancelToken::new();
        let events = testing::collect(transport.stream(req, token.clone()));
        assert_eq!(events, [TransportEvent::Failed { error }]);
        assert!(token.is_acknowledged());
    }
    assert!(shared.requests().is_empty());
    assert_eq!(http.stats().lanes_created, 0);
}

#[test]
fn disabled_tool_forwarding_cannot_silently_drop_active_functions() {
    use hyperreactor_kernel::transport::{ModelCapabilities, ModelRoute, ModelRouter};
    let disabled = ProviderConfig { send_tools: false, ..test_provider() };
    let (http, shared) = fake_for(disabled.clone(), Behavior::Body(vec![]), LaneLimits::default());
    let http = Arc::new(http);
    let router = ModelRouter::new(vec![ModelRoute::new(
        disabled, ModelCapabilities::default(), http.clone(),
    )]);
    for transport in [&router as &dyn ModelTransport, http.as_ref()] {
        for choice in [None, Some("auto"), Some("required")] {
            let mut req = full_request();
            req.tool_choice = choice.map(str::to_owned);
            let error = transport.check_request(&req).unwrap_err();
            assert!(error.contains("model.send_tools"));
            let events = testing::collect(transport.stream(req, CancelToken::new()));
            assert_eq!(events, [TransportEvent::Failed { error }]);
        }
        assert!(transport.check_request(&request()).is_ok());
    }
    assert!(shared.requests().is_empty());
    assert_eq!(http.stats().lanes_created, 0);
}

fn first_frame(name: &str) -> Vec<u8> {
    let bytes = fixture(name).as_bytes();
    let end = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .expect("first frame ends");
    bytes[..end + 2].to_vec()
}

#[test]
fn sequential_requests_reuse_one_lane() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    let first = testing::collect(transport.stream(request(), CancelToken::new()));
    let second = testing::collect(transport.stream(request(), CancelToken::new()));
    for events in [&first, &second] {
        assert_eq!(kinds(events).last(), Some(&"Completed"));
        assert_eq!(texts(events), ["C 1 2;", "S hello;", ""]);
    }
    let stats = transport.stats();
    assert_eq!(
        (
            stats.requests,
            stats.completed,
            stats.failed,
            stats.cancelled
        ),
        (2, 2, 0, 0)
    );
    assert_eq!(
        (
            stats.lanes_created,
            stats.lanes_reused,
            stats.lanes_discarded
        ),
        (1, 1, 0)
    );
    assert_eq!(shared.lane_ids(), [0, 0]);
    assert!(shared.shut_down().is_empty());
}

#[test]
fn concurrent_requests_run_on_distinct_lanes() {
    let gate = Arc::new(Gate::default());
    let (transport, shared) = fake_transport(Behavior::BodyThenGate(
        fixture("text").as_bytes().to_vec(),
        gate.clone(),
    ));
    let a = transport.stream(request(), CancelToken::new());
    let b = transport.stream(request(), CancelToken::new());
    // Both requests are in flight and have produced their first event; the
    // stream itself stops at the end of the body, behind the closed gate.
    assert!(a.recv_timeout(Duration::from_secs(5)).is_ok());
    assert!(b.recv_timeout(Duration::from_secs(5)).is_ok());
    let mut lanes = shared.lane_ids();
    lanes.sort_unstable();
    assert_eq!(lanes, [0, 1]);
    assert_eq!(transport.stats().lanes_created, 2);
    shared.release_all();
    for events in [testing::collect(a), testing::collect(b)] {
        assert_eq!(kinds(&events).last(), Some(&"Completed"));
        assert_eq!(texts(&events), ["C 1 2;", "S hello;", ""]);
    }
    assert_eq!(transport.stats().completed, 2);
    assert_eq!(transport.stats().lanes_discarded, 0);
}

#[test]
fn idle_lanes_are_capped() {
    let gate = Arc::new(Gate::default());
    let (transport, shared) = fake_transport(Behavior::BodyThenGate(
        fixture("text").as_bytes().to_vec(),
        gate.clone(),
    ));
    let streams: Vec<_> = (0..6)
        .map(|_| transport.stream(request(), CancelToken::new()))
        .collect();
    for rx in &streams {
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
    assert_eq!(transport.stats().lanes_created, 6);
    shared.release_all();
    for rx in streams {
        assert_eq!(kinds(&testing::collect(rx)).last(), Some(&"Completed"));
    }
    // Six lanes finished cleanly; the two that finish first are the least
    // recently used and do not stay. Which two depends on the finish order.
    let stats = transport.stats();
    assert_eq!(
        (stats.completed, stats.lanes_created, stats.lanes_discarded),
        (6, 6, 2)
    );
    let mut lanes = shared.lane_ids();
    lanes.sort_unstable();
    assert_eq!(lanes, [0, 1, 2, 3, 4, 5]);
    // The next request lands on one of the four warm lanes.
    let warm = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(kinds(&warm).last(), Some(&"Completed"));
    assert_eq!(transport.stats().lanes_reused, 1);
    // Which lanes were shut down. The fake records the backend id and its
    // interrupt flag together for every `open`, so this is a fact about
    // lanes. An earlier version of this test compared open positions with
    // lane ids and failed whenever the two orders differed.
    let shut_down = shared.shut_down();
    assert_eq!(shut_down.len(), 2, "{shut_down:?}");
    assert!(shut_down.iter().all(|id| *id < 6), "{shut_down:?}");
    let warm_lane = shared.lane_ids()[6];
    assert!(
        !shut_down.contains(&warm_lane),
        "the warm lane was not shut down"
    );
    // The same fact, read off the backend that served the seventh request.
    assert!(!shared.flag(6), "the warm lane was never interrupted");
}

#[test]
fn pruning_several_idle_lanes_removes_the_oldest_ones() {
    // The idle cap is lowered while three lanes are idle, so the next
    // request that finishes has to prune two lanes in one go. The oldest
    // two are lane 2 (finished first) and lane 0 (finished second); lane 1,
    // which just finished, is the newest and stays.
    //
    // Pruning by position after sorting by time removes the wrong lane, or
    // panics on a position that no longer exists, as soon as the doomed
    // lanes are not already in descending position order.
    let (transport, shared) = fake_transport(Behavior::StallEachOpen {
        bodies: vec![fixture("text").as_bytes().to_vec()],
    });
    let first = transport.stream(request(), CancelToken::new());
    assert!(first.recv_timeout(Duration::from_secs(5)).is_ok());
    let second = transport.stream(request(), CancelToken::new());
    assert!(second.recv_timeout(Duration::from_secs(5)).is_ok());
    let third = transport.stream(request(), CancelToken::new());
    assert!(third.recv_timeout(Duration::from_secs(5)).is_ok());
    assert_eq!(shared.lane_ids(), [0, 1, 2]);
    // Finish in the order 2, 0, 1.
    shared.gate(2).open();
    assert_eq!(kinds(&testing::collect(third)).last(), Some(&"Completed"));
    shared.gate(0).open();
    assert_eq!(kinds(&testing::collect(first)).last(), Some(&"Completed"));
    shared.gate(1).open();
    assert_eq!(kinds(&testing::collect(second)).last(), Some(&"Completed"));
    assert_eq!(transport.stats().lanes_discarded, 0);

    let transport = transport.with_lane_limits(LaneLimits {
        max_idle_lanes: 1,
        ..LaneLimits::default()
    });
    // The fourth request takes the most recently used idle lane, lane 1.
    let fourth_token = CancelToken::new();
    let fourth = transport.stream(request(), fourth_token.clone());
    assert!(fourth.recv_timeout(Duration::from_secs(5)).is_ok());
    assert_eq!(shared.lane_ids()[3], 1);
    shared.gate(3).open();
    assert_eq!(kinds(&testing::collect(fourth)).last(), Some(&"Completed"));
    assert!(
        fourth_token.is_acknowledged(),
        "the worker ran to its end instead of panicking inside the prune"
    );

    let stats = transport.stats();
    assert_eq!((stats.completed, stats.lanes_discarded), (4, 2));
    assert!(shared.flag(2), "lane 2 was shut down");
    assert!(shared.flag(0), "lane 0 was shut down");
    assert!(!shared.flag(3), "the lane that just finished stays");
    assert!(!shared.flag(1), "the lane that just finished stays");
}

#[test]
fn a_late_cancel_cannot_interrupt_the_next_request_on_the_same_lane() {
    // With one idle lane kept, a request that finishes while another lane
    // is idle prunes the older idle lane. The prune calls `interrupt` on
    // that lane's backend from inside `finish`, after the finished request
    // released its own lane. The action below runs at that point.
    let text = fixture("text").as_bytes().to_vec();
    let (transport, shared) = fake_transport_with_limits(
        Behavior::StallEachOpen {
            bodies: vec![
                text.clone(),
                text.clone(),
                text.clone(),
                text,
                first_frame("cancel"),
            ],
        },
        LaneLimits {
            max_idle_lanes: 1,
            ..LaneLimits::default()
        },
    );
    let first_token = CancelToken::new();
    let first = transport.stream(request(), first_token.clone());
    assert!(first.recv_timeout(Duration::from_secs(5)).is_ok());
    let second = transport.stream(request(), CancelToken::new());
    assert!(second.recv_timeout(Duration::from_secs(5)).is_ok());
    let third = transport.stream(request(), CancelToken::new());
    assert!(third.recv_timeout(Duration::from_secs(5)).is_ok());
    shared.gate(1).open();
    assert_eq!(kinds(&testing::collect(second)).last(), Some(&"Completed"));
    shared.gate(2).open();
    assert_eq!(kinds(&testing::collect(third)).last(), Some(&"Completed"));
    let fourth = transport.stream(request(), CancelToken::new());
    assert!(fourth.recv_timeout(Duration::from_secs(5)).is_ok());
    shared.gate(3).open();
    assert_eq!(kinds(&testing::collect(fourth)).last(), Some(&"Completed"));

    // Lane 2 is the only idle lane now. The first request, on lane 0, is
    // the next to finish: it releases lane 0, prunes lane 2, and only then
    // takes its own interrupt back.
    let fifth_transport = transport.clone();
    let fifth_token = first_token.clone();
    let fifth_shared = shared.clone();
    shared.on_interrupt(2, move || {
        // Lane 0 is idle, and the first request has not been fully wound
        // down. The next request takes that lane.
        let fifth = fifth_transport.stream(request(), CancelToken::new());
        assert!(fifth.recv_timeout(Duration::from_secs(5)).is_ok());
        // Now the first request's cancel arrives.
        fifth_token.cancel();
        fifth_shared.hand(fifth);
    });
    shared.gate(0).open();
    assert_eq!(kinds(&testing::collect(first)).last(), Some(&"Completed"));

    let fifth = shared.take_handed();
    assert!(
        !shared.flag(4),
        "the next request's lane was interrupted by the old token"
    );
    shared.gate(4).open();
    let events = testing::collect(fifth);
    assert_eq!(
        events.last(),
        Some(&TransportEvent::Failed {
            error: "incomplete stream: connection closed before completion".into()
        }),
        "the next request ran to its own end"
    );
    assert_eq!(transport.stats().failed, 1);
}

#[test]
fn lane_limits_default_to_sixteen() {
    let (transport, _) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    assert_eq!(transport.lane_limits(), LaneLimits::default());
    assert_eq!(LaneLimits::default().max_lanes, 16);
}

#[test]
fn a_request_beyond_the_lane_limit_fails_as_busy() {
    let (transport, shared) = fake_transport_with_limits(
        Behavior::StallEachOpen {
            bodies: vec![fixture("text").as_bytes().to_vec()],
        },
        LaneLimits {
            max_lanes: 2,
            acquire_timeout: Duration::from_millis(100),
            ..LaneLimits::default()
        },
    );
    let first = transport.stream(request(), CancelToken::new());
    let second = transport.stream(request(), CancelToken::new());
    assert!(first.recv_timeout(Duration::from_secs(5)).is_ok());
    assert!(second.recv_timeout(Duration::from_secs(5)).is_ok());
    let started = Instant::now();
    let third = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(
        third,
        [TransportEvent::Failed {
            error: "transport busy: 2 lanes in flight, waited 100 ms".into()
        }]
    );
    assert!(started.elapsed() >= Duration::from_millis(100));
    let stats = transport.stats();
    assert_eq!(
        (stats.lanes_created, stats.failed, stats.completed),
        (2, 1, 0)
    );
    assert_eq!(shared.opens.load(Ordering::SeqCst), 2);
    shared.release_all();
    assert_eq!(kinds(&testing::collect(first)).last(), Some(&"Completed"));
    assert_eq!(kinds(&testing::collect(second)).last(), Some(&"Completed"));
}

#[test]
fn a_waiting_request_takes_the_lane_that_frees_up() {
    let (transport, shared) = fake_transport_with_limits(
        Behavior::StallEachOpen {
            bodies: vec![fixture("text").as_bytes().to_vec()],
        },
        LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_secs(5),
            ..LaneLimits::default()
        },
    );
    let first = transport.stream(request(), CancelToken::new());
    assert!(first.recv_timeout(Duration::from_secs(5)).is_ok());
    let second = transport.stream(request(), CancelToken::new());
    // The second request has no lane yet.
    assert!(second.recv_timeout(Duration::from_millis(50)).is_err());
    shared.gate(0).open();
    assert!(second.recv_timeout(Duration::from_secs(5)).is_ok());
    shared.gate(1).open();
    for events in [testing::collect(first), testing::collect(second)] {
        assert_eq!(kinds(&events).last(), Some(&"Completed"));
    }
    let stats = transport.stats();
    assert_eq!(
        (stats.lanes_created, stats.lanes_reused, stats.completed),
        (1, 1, 2)
    );
}

#[test]
fn a_waiting_request_can_be_cancelled() {
    // No signal reaches the test from inside the lane wait. The closest
    // deterministic observation is that the second request's worker has
    // started (`requests` counts workers) while the only lane is still
    // held. From then on the cancel is seen either by the first check of
    // the wait or by the check in front of it; both end the stream with
    // `Cancelled`, and neither opens a connection. The bounds below exist
    // only so that a lost wake-up fails the test instead of hanging it.
    const LOOSE: Duration = Duration::from_secs(2);
    let (transport, shared) = fake_transport_with_limits(
        Behavior::StallEachOpen {
            bodies: vec![fixture("text").as_bytes().to_vec()],
        },
        LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_secs(5),
            ..LaneLimits::default()
        },
    );
    let first = transport.stream(request(), CancelToken::new());
    assert!(first.recv_timeout(LOOSE).is_ok());
    let waiting = CancelToken::new();
    let second = transport.stream(request(), waiting.clone());
    let started = Instant::now();
    while transport.stats().requests < 2 {
        assert!(started.elapsed() < LOOSE, "the second worker did not start");
        thread::sleep(Duration::from_millis(1));
    }
    // The lane is still held: the second request has nowhere to go.
    assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
    waiting.cancel();
    assert_eq!(second.recv_timeout(LOOSE), Ok(TransportEvent::Cancelled));
    assert!(waiting.wait_acknowledged(LOOSE));
    assert!(
        second.recv_timeout(LOOSE).is_err(),
        "channel closes after the terminal event"
    );
    // The request that holds the lane is untouched.
    assert!(!shared.flag(0));
    shared.gate(0).open();
    assert_eq!(kinds(&testing::collect(first)).last(), Some(&"Completed"));
    assert_eq!(transport.stats().cancelled, 1);
    assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
}

#[test]
fn a_cancelled_request_does_not_disturb_the_next_one() {
    // The first request stalls after one delta; every later request is a
    // complete stream.
    let (transport, shared) = fake_transport(Behavior::FirstStall {
        first: first_frame("cancel"),
        then: fixture("text").as_bytes().to_vec(),
        gate: Arc::new(Gate::default()),
    });
    let cancelled = CancelToken::new();
    let first = transport.stream(request(), cancelled.clone());
    assert!(matches!(
        first.recv_timeout(Duration::from_secs(5)),
        Ok(TransportEvent::TextDelta(_))
    ));
    cancelled.cancel();
    assert!(testing::collect(first).last().unwrap().is_cancelled());

    // A fresh lane serves the next request: the old backend is flagged, the
    // new one is not.
    let second = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(kinds(&second).last(), Some(&"Completed"));
    let stats = transport.stats();
    assert_eq!((stats.cancelled, stats.completed), (1, 1));
    assert_eq!((stats.lanes_created, stats.lanes_discarded), (2, 1));
    assert_eq!(shared.lane_ids(), [0, 1]);
    assert_eq!(shared.shut_down(), [0]);
}

#[test]
fn cancel_during_connect_reports_cancelled() {
    // Signals, not wall clock: the fake backend reports when its connection
    // attempt has started. The bounds below exist only so that a lost
    // signal fails the test instead of hanging it.
    const LOOSE: Duration = Duration::from_secs(2);
    let gate = Arc::new(Gate::default());
    let (transport, shared) = fake_transport(Behavior::OpenThenError(
        gate,
        HttpFailure::connect("io: connection reset"),
    ));
    let state = shared.state();
    let cancel = CancelToken::new();
    let rx = transport.stream(request(), cancel.clone());
    // The attempt has started. A cancel from here on interrupts it, or is
    // seen when it fails; both end the stream with `Cancelled`.
    assert_eq!(state.recv_timeout(LOOSE), Ok("connecting"));
    cancel.cancel();
    assert_eq!(rx.recv_timeout(LOOSE), Ok(TransportEvent::Cancelled));
    assert!(cancel.wait_acknowledged(LOOSE));
    assert!(
        rx.recv_timeout(LOOSE).is_err(),
        "channel closes after the terminal event"
    );
    assert_eq!(transport.stats().cancelled, 1);
    assert_eq!(transport.stats().failed, 0);
}

#[test]
fn a_cancel_after_completion_never_hits_the_next_request() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    for _ in 0..64 {
        let late = CancelToken::new();
        let first = testing::collect(transport.stream(request(), late.clone()));
        assert_eq!(kinds(&first).last(), Some(&"Completed"));
        late.cancel();
        let second = testing::collect(transport.stream(request(), CancelToken::new()));
        assert_eq!(kinds(&second).last(), Some(&"Completed"));
    }
    let stats = transport.stats();
    assert_eq!(
        (stats.completed, stats.failed, stats.cancelled),
        (128, 0, 0)
    );
    assert_eq!((stats.lanes_created, stats.lanes_reused), (1, 127));
    assert!(shared.shut_down().is_empty());
}

#[test]
fn a_cancel_racing_completion_never_hits_the_next_request() {
    let (transport, _) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    let mut rng = Rng(0xC0FF_EE00_1234_5678);
    for _ in 0..64 {
        let racing = CancelToken::new();
        let first = transport.stream(request(), racing.clone());
        let delay = rng.next() % 2_000;
        thread::sleep(Duration::from_micros(delay));
        racing.cancel();
        let first = testing::collect(first);
        let last = first.last().expect("terminal event");
        assert!(last.is_terminal(), "{last:?}");
        let second = testing::collect(transport.stream(request(), CancelToken::new()));
        assert_eq!(kinds(&second).last(), Some(&"Completed"));
    }
    assert_eq!(transport.stats().requests, 128);
    assert_eq!(transport.stats().failed, 0);
}

#[test]
fn interrupted_and_failed_requests_discard_their_lane() {
    let (transport, shared) = fake_transport(Behavior::BodyThenError(
        first_frame("cancel"),
        io::ErrorKind::ConnectionReset,
    ));
    let events = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(
        events.last(),
        Some(&TransportEvent::Failed {
            error: "connection interrupted (ConnectionReset)".into()
        })
    );
    assert_eq!(transport.stats().lanes_discarded, 1);
    let _ = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(shared.lane_ids(), [0, 1]);
}

#[derive(Clone, Copy, Debug)]
enum BackendFault {
    Factory,
    Open,
    Read,
    Drain,
    ReaderDrop,
}

struct UnwindingReader(&'static [u8]);

impl Read for UnwindingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        assert!(!self.0.is_empty(), "synthetic backend panic");
        self.0.read(buf)
    }
}

struct UnwindingBackend(Option<BackendFault>);

struct DropPanic(&'static [u8]);

impl Read for DropPanic {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Drop for DropPanic {
    fn drop(&mut self) {
        panic!("synthetic backend panic");
    }
}

impl HttpBackend for UnwindingBackend {
    fn open(&self, _: &HttpRequest) -> Result<Box<dyn Read>, HttpFailure> {
        match self.0 {
            Some(BackendFault::Open) => panic!("synthetic backend panic"),
            Some(BackendFault::Read) => Ok(Box::new(UnwindingReader(b""))),
            Some(BackendFault::Drain) => Ok(Box::new(UnwindingReader(fixture("text").as_bytes()))),
            Some(BackendFault::ReaderDrop) => {
                Ok(Box::new(DropPanic(b"data: {\"type\":\"response.completed\"}\n\n")))
            }
            Some(BackendFault::Factory) => unreachable!(),
            None => Ok(Box::new(fixture("text").as_bytes())),
        }
    }

    fn interrupt(&self) {}
}

fn faulty_once(fault: BackendFault) -> HttpTransport {
    let first = AtomicBool::new(true);
    let make = move || -> Box<dyn HttpBackend> {
        let fail = first.swap(false, Ordering::AcqRel);
        if fail && matches!(fault, BackendFault::Factory) {
            panic!("synthetic backend panic");
        }
        Box::new(UnwindingBackend(fail.then_some(fault)))
    };
    HttpTransport::with_backend(test_provider(), KEY, Arc::new(make)).with_lane_limits(LaneLimits {
        max_lanes: 1,
        max_idle_lanes: 1,
        acquire_timeout: Duration::ZERO,
    })
}

fn assert_http_recovers(fault: BackendFault) {
    let http = faulty_once(fault);
    let token = CancelToken::new();
    let events = testing::collect(http.stream(request(), token.clone()));
    let idle = http.wait_quiescent(Duration::from_secs(1));
    let stats = http.stats();
    let next = testing::collect(http.stream(request(), CancelToken::new()));
    assert!(
        token.is_acknowledged() && idle && stats.in_flight == 0 && stats.lanes_busy == 0,
        "{fault:?} ack={} idle={idle} stats={stats:?} events={events:?} next={next:?}",
        token.is_acknowledged()
    );
    assert_eq!(events.iter().filter(|event| event.is_terminal()).count(), 1);
    if matches!(fault, BackendFault::Drain) {
        assert!(matches!(events.last(), Some(TransportEvent::Completed { .. })));
        assert_eq!((stats.completed, stats.failed), (1, 0));
    } else {
        assert!(matches!(&events[..], [TransportEvent::Failed { error }] if !error.contains("synthetic")));
        assert_eq!((stats.completed, stats.failed), (0, 1));
    }
    assert_eq!(stats.lanes_discarded, u64::from(!matches!(fault, BackendFault::Factory)));
    assert!(matches!(next.last(), Some(TransportEvent::Completed { .. })));
    assert!(http.wait_quiescent(Duration::from_secs(1)));
}

#[test]
fn http_worker_recovers_from_factory_panic() {
    assert_http_recovers(BackendFault::Factory);
}

#[test]
fn http_worker_recovers_from_open_panic() {
    assert_http_recovers(BackendFault::Open);
}

#[test]
fn http_worker_recovers_from_read_panic() {
    assert_http_recovers(BackendFault::Read);
}

#[test]
fn http_worker_keeps_the_single_terminal_on_drain_panic() {
    assert_http_recovers(BackendFault::Drain);
}

#[test]
fn http_worker_closed_receiver_never_counts_a_rejected_panic_outcome() {
    use hyperreactor_kernel::transport::EventSink;
    for fault in [BackendFault::Factory, BackendFault::Open, BackendFault::Read, BackendFault::ReaderDrop] {
        let http = faulty_once(fault);
        let (sink, rx, _, _) = EventSink::new(|| {});
        drop(rx);
        let token = CancelToken::new();
        http.stream_into(request(), token.clone(), sink);
        assert!(token.wait_acknowledged(Duration::from_secs(5)));
        assert!(http.wait_quiescent(Duration::from_secs(1)));
        let stats = http.stats();
        assert_eq!((stats.completed, stats.failed, stats.cancelled), (0, 0, 0), "{fault:?}");
        assert_eq!(stats.lanes_discarded, u64::from(!matches!(fault, BackendFault::Factory)));
    }
}

#[test]
fn http_worker_cancel_during_factory_panic_remains_a_cancellation() {
    let (entered, started) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let make = move || -> Box<dyn HttpBackend> {
        entered.send(()).unwrap();
        wait.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        panic!("synthetic backend panic");
    };
    let http = HttpTransport::with_backend(test_provider(), KEY, Arc::new(make));
    let token = CancelToken::new();
    let rx = http.stream(request(), token.clone());
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    token.cancel();
    assert!(!token.is_acknowledged());
    resume.send(()).unwrap();
    assert_eq!(testing::collect(rx), [TransportEvent::Cancelled]);
    assert!(token.is_acknowledged());
    assert!(http.wait_quiescent(Duration::from_secs(1)));
    let stats = http.stats();
    assert_eq!((stats.completed, stats.failed, stats.cancelled), (0, 0, 1));
    assert_eq!(stats.lanes_created, 0);
}

#[test]
fn http_worker_prewarm_reports_backend_panics_and_returns_the_lane() {
    for fault in [BackendFault::Factory, BackendFault::Open, BackendFault::Read] {
        let http = faulty_once(fault);
        let error = http.prewarm("test-model", None).unwrap_err();
        assert!(!error.to_string().contains("synthetic"));
        assert!(http.quiescent());
        http.prewarm("test-model", None).unwrap();
    }
}

#[test]
fn http_worker_discard_panic_does_not_lose_the_acknowledgement() {
    let (http, shared) = fake_transport_with_limits(
        Behavior::Body(fixture("text").as_bytes().to_vec()),
        LaneLimits { max_idle_lanes: 0, ..LaneLimits::default() },
    );
    shared.on_interrupt(0, || panic!("synthetic backend panic"));
    let token = CancelToken::new();
    let events = testing::collect(http.stream(request(), token.clone()));
    assert!(matches!(events.last(), Some(TransportEvent::Completed { .. })));
    assert!(token.is_acknowledged());
    assert_eq!(http.stats().completed, 1);
    assert_eq!(shared.shut_down(), [0]);
}

#[test]
fn http_worker_interrupt_panic_does_not_unwind_the_cancelling_thread() {
    struct Blocked {
        started: mpsc::Sender<()>,
        resume: Mutex<Receiver<()>>,
    }
    impl HttpBackend for Blocked {
        fn open(&self, _: &HttpRequest) -> Result<Box<dyn Read>, HttpFailure> {
            self.started.send(()).unwrap();
            self.resume.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(Box::new(io::empty()))
        }
        fn interrupt(&self) {
            panic!("synthetic backend panic");
        }
    }
    let (started, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let blocked = Mutex::new(Some(Blocked { started, resume: Mutex::new(resume) }));
    let make = move || -> Box<dyn HttpBackend> {
        match blocked.lock().unwrap().take() {
            Some(first) => Box::new(first),
            None => Box::new(UnwindingBackend(None)),
        }
    };
    let http = HttpTransport::with_backend(test_provider(), KEY, Arc::new(make))
        .with_lane_limits(LaneLimits { max_lanes: 1, max_idle_lanes: 1, acquire_timeout: Duration::ZERO });
    let token = CancelToken::new();
    let first = http.stream(request(), token.clone());
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    token.cancel();
    assert!(!token.is_acknowledged());
    assert_eq!(http.stats().lanes_busy, 1);
    release.send(()).unwrap();
    assert_eq!(testing::collect(first), [TransportEvent::Cancelled]);
    assert!(token.is_acknowledged());
    let next = testing::collect(http.stream(request(), CancelToken::new()));
    assert!(matches!(next.last(), Some(TransportEvent::Completed { .. })));
    assert_eq!(http.stats().lanes_created, 2);
}

// Hold one factory call independently of any established backend. The
// timeout only catches a lost signal, never orders cancellation or admission.
fn held_http_factory(after: usize) -> (HttpTransport, Receiver<()>, mpsc::Sender<()>) {
    let (entered, started) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let next = AtomicUsize::new(0);
    let make = move || -> Box<dyn HttpBackend> {
        let id = next.fetch_add(1, Ordering::SeqCst);
        if id == after {
            entered.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            panic!("synthetic backend panic");
        }
        let behavior = if id < after {
            Behavior::BodyThenGate(first_frame("cancel"), Arc::new(Gate::default()))
        } else {
            Behavior::Body(fixture("text").as_bytes().to_vec())
        };
        Box::new(FakeBackend {
            id,
            behavior,
            interrupted: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Shared::default()),
        })
    };
    let http =
        HttpTransport::with_backend(test_provider(), KEY, Arc::new(make)).with_lane_limits(LaneLimits {
            max_lanes: after + 1,
            max_idle_lanes: 1,
            acquire_timeout: Duration::ZERO,
        });
    (http, started, resume)
}

#[test]
fn http_factory_cannot_hold_up_another_lanes_cancellation() {
    let (http, started, resume) = held_http_factory(1);
    let token = CancelToken::new();
    let first = http.stream(request(), token.clone());
    assert!(matches!(first.recv_timeout(Duration::from_secs(5)), Ok(TransportEvent::TextDelta(_))));
    let other = http.stream(request(), CancelToken::new());
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let cancel = token.clone();
    let caller = thread::spawn(move || cancel.cancel());
    let settled_while_held = token.wait_acknowledged(Duration::from_secs(2));
    resume.send(()).unwrap();
    caller.join().unwrap();
    assert_eq!(testing::collect(first), [TransportEvent::Cancelled]);
    assert!(matches!(&testing::collect(other)[..], [TransportEvent::Failed { .. }]));
    assert!(settled_while_held, "the other factory blocked the first worker's cancellation");
    assert!(http.wait_quiescent(Duration::from_secs(1)));
    assert_eq!((http.stats().cancelled, http.stats().failed), (1, 1));
}

#[test]
fn http_factory_reserves_capacity_and_prevents_false_prewarm_quiescence() {
    let (http, started, resume) = held_http_factory(0);
    let warming = http.clone();
    let first = thread::spawn(move || warming.prewarm("test-model", None));
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let probe = http.clone();
    let (done, result) = mpsc::channel();
    let check = thread::spawn(move || {
        let idle = probe.quiescent();
        let waited = probe.wait_quiescent(Duration::ZERO);
        done.send((idle, waited, probe.prewarm("test-model", None))).unwrap();
    });
    let while_held = result.recv_timeout(Duration::from_secs(2));
    resume.send(()).unwrap();
    assert!(matches!(first.join().unwrap(), Err(TransportError::Backend(_))));
    check.join().unwrap();
    let (idle, waited, admission) = while_held.expect("a stalled factory blocked the pool");
    assert!(!idle && !waited);
    assert!(matches!(admission, Err(TransportError::Busy { lanes: 1, waited_ms: 0 })));
    assert!(http.quiescent());
    assert_eq!(http.stats().lanes_created, 0);
    http.prewarm("test-model", None).unwrap();
    assert_eq!(http.stats().lanes_created, 1);
}

#[test]
fn http_factory_shrink_counts_a_pending_creation_before_reusing_an_idle_lane() {
    let (http, started, resume) = held_http_factory(0);
    let limits = LaneLimits { max_lanes: 2, ..http.lane_limits() };
    let http = http.with_lane_limits(limits);
    let warming = http.clone();
    let first = thread::spawn(move || warming.prewarm("test-model", None));
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    http.prewarm("test-model", None).unwrap();
    let limits = LaneLimits { max_lanes: 1, ..http.lane_limits() };
    let http = http.with_lane_limits(limits);
    let during = http.prewarm("test-model", None);
    resume.send(()).unwrap();
    assert!(matches!(first.join().unwrap(), Err(TransportError::Backend(_))));
    assert!(matches!(during, Err(TransportError::Busy { lanes: 1, waited_ms: 0 })), "{during:?}");
    http.prewarm("test-model", None).unwrap();
    assert_eq!((http.stats().lanes_created, http.stats().lanes_reused), (1, 1));
}

#[test]
fn http_factory_shrink_keeps_older_leases_but_limits_new_work() {
    let (http, shared) = fake_transport_with_limits(
        Behavior::FirstStall {
            first: first_frame("cancel"),
            then: fixture("text").as_bytes().to_vec(),
            gate: Arc::new(Gate::default()),
        },
        LaneLimits { max_lanes: 2, max_idle_lanes: 1, acquire_timeout: Duration::ZERO },
    );
    let token = CancelToken::new();
    let first = http.stream(request(), token.clone());
    assert!(first.recv_timeout(Duration::from_secs(5)).is_ok());
    http.prewarm("test-model", None).unwrap();
    let limits = LaneLimits { max_lanes: 1, ..http.lane_limits() };
    let http = http.with_lane_limits(limits);
    let during = http.prewarm("test-model", None);
    assert!(!token.is_acknowledged());
    assert!(!shared.flag(0));
    token.cancel();
    assert_eq!(testing::collect(first), [TransportEvent::Cancelled]);
    assert!(matches!(during, Err(TransportError::Busy { lanes: 1, waited_ms: 0 })), "{during:?}");
    http.prewarm("test-model", None).unwrap();
    assert_eq!(shared.lane_ids(), [0, 1, 1]);
}

#[test]
fn dropping_the_receiver_stops_the_request() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("cancel").as_bytes().to_vec()));
    let cancel = CancelToken::new();
    let rx = transport.stream(request(), cancel.clone());
    drop(rx);
    assert!(cancel.wait_acknowledged(Duration::from_secs(5)));
    assert_eq!(shared.opens.load(Ordering::SeqCst), 1);
    assert_eq!(transport.stats().lanes_discarded, 1);
}

#[test]
fn a_request_refused_before_any_connection_still_ends_cleanly() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    let mut wrong = request();
    wrong.provider = "elsewhere".into();
    let events = testing::collect(transport.stream(wrong, CancelToken::new()));
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "unknown provider elsewhere, this transport serves test".into()
        }]
    );
    assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
    assert_eq!(transport.stats().lanes_created, 0);
}

#[test]
fn prewarm_sends_a_minimal_request_and_keeps_the_lane() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    transport.prewarm("test-model", None).unwrap();
    assert_eq!(shared.lane_ids(), [0]);
    let body: Value = serde_json::from_str(&shared.requests()[0].1.body).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "test-model",
            "stream": true,
            "input": [{"role": "user", "content": "ping"}],
            "max_output_tokens": 1,
        })
    );
    assert_eq!(
        shared.requests()[0].1.accept.as_deref(),
        Some("text/event-stream")
    );

    let events = testing::collect(transport.stream(request(), CancelToken::new()));
    assert_eq!(kinds(&events).last(), Some(&"Completed"));
    let stats = transport.stats();
    assert_eq!(
        (
            stats.lanes_created,
            stats.lanes_reused,
            stats.lanes_discarded
        ),
        (1, 1, 0)
    );
}

#[test]
fn the_credential_is_absent_from_debug_output_and_errors() {
    let (transport, shared) = fake_transport(Behavior::OpenError(HttpFailure::status(
        401,
        format!("unauthorized for {KEY}"),
    )));
    let debug = format!("{transport:?} {transport:?}");
    assert!(!debug.contains(KEY), "{debug}");
    assert!(debug.contains("<redacted>"));

    let cancel = CancelToken::new();
    let events = testing::collect(transport.stream(request(), cancel.clone()));
    let rendered = format!("{events:?}");
    assert!(!rendered.contains(KEY), "{rendered}");
    assert_eq!(
        events,
        [TransportEvent::Failed {
            error: "HTTP 401: unauthorized for [redacted]".into()
        }]
    );
    assert!(cancel.is_acknowledged());

    let (_, request) = shared.requests().pop().unwrap();
    assert_eq!(request.authorization, format!("Bearer {KEY}"));
    let request_debug = format!("{request:?}");
    assert!(!request_debug.contains(KEY), "{request_debug}");
    assert!(request_debug.contains("<redacted>"));
}

#[cfg(feature = "ureq")]
#[test]
fn the_ureq_transport_is_built_without_io_and_hides_the_credential() {
    let transport = HttpTransport::ureq(ProviderConfig::deepseek_official(), KEY);
    let debug = format!("{transport:?}");
    assert!(!debug.contains(KEY), "{debug}");
    assert!(debug.contains("<redacted>"));
    assert_eq!(transport.stats(), Default::default());
    assert_eq!(transport.provider().name, "deepseek-official");
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

#[test]
fn cancel_ends_a_blocked_in_memory_stream() {
    // Ordered by signals, not by wall clock. A tight upper bound such as
    // 100 ms turns scheduler jitter into a failure without checking anything
    // more; the bounds below exist only so that a lost signal fails the
    // test instead of hanging it.
    const LOOSE: Duration = Duration::from_secs(2);
    struct BlockingReader {
        head: &'static [u8],
        pos: usize,
        gate: Arc<Gate>,
        state: mpsc::Sender<&'static str>,
        log: Arc<Mutex<Vec<&'static str>>>,
    }
    impl Read for BlockingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos < self.head.len() {
                let n = (self.head.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.head[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            // The only way out of this wait is `gate.open()`: the flag
            // handed to the gate is never set.
            self.log.lock().unwrap().push("blocked");
            let _ = self.state.send("blocked");
            self.gate.wait_or(&AtomicBool::new(false));
            self.log.lock().unwrap().push("released");
            let _ = self.state.send("released");
            Ok(0)
        }
    }
    let head: &'static [u8] = Box::leak(first_frame("cancel").into_boxed_slice());
    let gate = Arc::new(Gate::default());
    let cancel = CancelToken::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let (state_tx, state_rx) = mpsc::channel();
    let worker = {
        let cancel = cancel.clone();
        let gate = gate.clone();
        let log = log.clone();
        thread::spawn(move || {
            let mut reader = BlockingReader {
                head,
                pos: 0,
                gate,
                state: state_tx,
                log: log.clone(),
            };
            pump(&mut reader, &cancel, &PumpOptions::default(), |event| {
                log.lock().unwrap().push(event.kind());
                tx.send(event).is_ok()
            })
        })
    };
    assert_eq!(
        rx.recv_timeout(LOOSE),
        Ok(TransportEvent::TextDelta("tick 0 ".into()))
    );
    // Wait until the pump thread is inside the blocked read. A cancel that
    // arrives earlier would be seen at the top of the loop, before any
    // read blocks, and the stream would end without ever blocking.
    assert_eq!(state_rx.recv_timeout(LOOSE), Ok("blocked"));
    cancel.cancel();
    // The backend's interrupt is what releases a blocked read; here the
    // test stands in for it. The flag alone does not.
    gate.open();
    // Wait for the read to come back before looking at the outcome.
    assert_eq!(state_rx.recv_timeout(LOOSE), Ok("released"));
    assert_eq!(rx.recv_timeout(LOOSE), Ok(TransportEvent::Cancelled));
    assert!(
        rx.recv_timeout(LOOSE).is_err(),
        "channel closes after the terminal event"
    );
    assert_eq!(worker.join().unwrap().end, StreamEnd::Cancelled);
    // The pump thread wrote this log itself, so its order is the order of
    // the actions: the terminal event was produced after the read was
    // released, never while the read was blocked.
    assert_eq!(
        *log.lock().unwrap(),
        ["TextDelta", "blocked", "released", "Cancelled"]
    );
}

#[test]
fn cancel_unblocks_a_stalled_transport_request() {
    // Signals, not wall clock: the fake backend reports when its read is
    // blocked and when the interrupt released it. The bounds below exist
    // only so that a lost signal fails the test instead of hanging it.
    const LOOSE: Duration = Duration::from_secs(2);
    let gate = Arc::new(Gate::default());
    let (transport, shared) =
        fake_transport(Behavior::BodyThenGate(first_frame("cancel"), gate.clone()));
    let state = shared.state();
    let cancel = CancelToken::new();
    let rx = transport.stream(request(), cancel.clone());
    assert!(matches!(
        rx.recv_timeout(LOOSE),
        Ok(TransportEvent::TextDelta(_))
    ));
    assert_eq!(state.recv_timeout(LOOSE), Ok("connecting"));
    // The read is blocked before the cancel: from here the stream can only
    // end through the interrupt the cancel triggers.
    assert_eq!(state.recv_timeout(LOOSE), Ok("blocked"));
    cancel.cancel();
    assert_eq!(state.recv_timeout(LOOSE), Ok("released"));
    assert_eq!(rx.recv_timeout(LOOSE), Ok(TransportEvent::Cancelled));
    assert!(cancel.wait_acknowledged(LOOSE));
    assert!(
        rx.recv_timeout(LOOSE).is_err(),
        "channel closes after the terminal event"
    );
    assert_eq!(shared.shut_down(), [0]);
    assert_eq!(transport.stats().cancelled, 1);
}

#[test]
fn cancel_before_the_request_opens_no_connection() {
    let (transport, shared) = fake_transport(Behavior::Body(fixture("text").as_bytes().to_vec()));
    let cancel = CancelToken::new();
    cancel.cancel();
    let events = testing::collect(transport.stream(request(), cancel.clone()));
    assert_eq!(events, [TransportEvent::Cancelled]);
    assert!(cancel.is_acknowledged());
    assert_eq!(shared.opens.load(Ordering::SeqCst), 0);
    assert_eq!(transport.stats().lanes_created, 0);
}

#[test]
fn cancel_is_idempotent_and_waits_for_confirmation() {
    let token = CancelToken::new();
    assert!(!token.is_cancelled() && !token.is_acknowledged());
    assert!(!token.wait_acknowledged(Duration::from_millis(1)));
    token.cancel();
    token.cancel();
    assert!(token.is_cancelled());
    assert!(!token.is_acknowledged());
    token.acknowledge();
    assert!(token.is_acknowledged());
    assert!(token.wait_acknowledged(Duration::from_millis(1)));
    let debug = format!("{token:?}");
    assert!(debug.contains("cancelled: true") && debug.contains("acknowledged: true"));
}

#[test]
fn cancel_ends_a_blocked_script() {
    // The scripted transport reports nothing about its `Block` step, so
    // the event in front of it is the closest thing to an "entered the
    // block" signal. The outcome does not depend on where the cancel
    // lands: the script checks the flag before each event and while it
    // blocks, and both paths end the stream with `Cancelled`. The bounds
    // below exist only so that a lost wake-up fails the test instead of
    // hanging it.
    const LOOSE: Duration = Duration::from_secs(2);
    let transport = ScriptedTransport::once(vec![
        Step::Event(TransportEvent::TextDelta("first".into())),
        Step::Block,
        Step::Event(TransportEvent::TextDelta("never".into())),
    ]);
    let cancel = CancelToken::new();
    let rx = transport.stream(request(), cancel.clone());
    assert_eq!(
        rx.recv_timeout(LOOSE),
        Ok(TransportEvent::TextDelta("first".into()))
    );
    cancel.cancel();
    assert_eq!(rx.recv_timeout(LOOSE), Ok(TransportEvent::Cancelled));
    assert!(cancel.wait_acknowledged(LOOSE));
    assert!(
        rx.recv_timeout(LOOSE).is_err(),
        "channel closes after the terminal event"
    );
}

// ---------------------------------------------------------------------------
// Scripted transport
// ---------------------------------------------------------------------------

#[test]
fn scripted_transport_plays_one_script_per_request() {
    let done = |text: &str| {
        vec![
            Step::Event(TransportEvent::TextDelta(text.into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]
    };
    let transport = ScriptedTransport::new(vec![done("one"), done("two")]);
    let by_ref: &dyn ModelTransport = &transport;
    let first = testing::collect(by_ref.stream(request(), CancelToken::new()));
    let second = testing::collect(by_ref.stream(request(), CancelToken::new()));
    assert_eq!(texts(&first), ["one"]);
    assert_eq!(texts(&second), ["two"]);
    assert_eq!(kinds(&first).last(), Some(&"Completed"));
    assert_eq!(transport.pending(), 0);
    assert_eq!(transport.requests().len(), 2);
    assert_eq!(transport.requests()[1], request());

    // A third request has no script left and says so.
    let third = testing::collect(by_ref.stream(request(), CancelToken::new()));
    assert_eq!(
        third,
        [TransportEvent::Failed {
            error: "scripted transport has no script left".into()
        }]
    );
}

#[test]
fn scripted_transport_repeats_waits_and_stops_at_a_terminal_event() {
    let transport = ScriptedTransport::repeating(vec![
        Step::Wait(Duration::from_millis(10)),
        Step::Event(TransportEvent::ReasoningDelta("think".into())),
        Step::Event(TransportEvent::Completed { usage: None }),
        Step::Event(TransportEvent::TextDelta("after the end".into())),
    ]);
    for _ in 0..3 {
        let events = testing::collect(transport.stream(request(), CancelToken::new()));
        assert_eq!(kinds(&events), ["ReasoningDelta", "Completed"]);
    }
    assert_eq!(transport.pending(), 0);
    assert_eq!(transport.requests().len(), 3);
}

// ---------------------------------------------------------------------------
// Archive replay
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Replay {
    records: usize,
    unparsed: Vec<String>,
    counts: BTreeMap<String, u64>,
    texts: Vec<(String, String)>,
    usages: Vec<(u64, u64)>,
}

/// Replays an archived JSONL file: every record is rebuilt into an SSE
/// stream, pumped, and the mapped events are counted.
fn replay_archive(file: &str) -> Replay {
    let path = format!("{}/benchmarks/{file}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    let mut replay = Replay::default();
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        replay.records += 1;
        let record: Value = match serde_json::from_str(line) {
            Ok(record) => record,
            Err(e) => {
                replay
                    .unparsed
                    .push(format!("record {}: not JSON ({e})", number + 1));
                continue;
            }
        };
        let stream = match archive_record_to_sse(&record) {
            Ok(stream) => stream,
            Err(reason) => {
                replay
                    .unparsed
                    .push(format!("record {}: {reason}", number + 1));
                continue;
            }
        };
        let (events, report) = run_pump(stream.as_bytes());
        for (name, count) in &report.counts {
            *replay.counts.entry(name.clone()).or_default() += count;
        }
        let kind = record["kind"].as_str().unwrap_or("?").to_owned();
        replay.texts.push((kind, texts(&events).concat()));
        match events.last() {
            Some(TransportEvent::Completed { .. }) => {
                replay.usages.push(usage_of(events.last().unwrap()))
            }
            other => replay
                .unparsed
                .push(format!("record {}: no completion ({other:?})", number + 1)),
        }
    }
    replay
}

fn count_of(replay: &Replay, name: &str) -> u64 {
    replay.counts.get(name).copied().unwrap_or(0)
}

#[test]
fn archive_official_replay_counts_events() {
    let replay = replay_archive("deepseek-symbols.jsonl");
    eprintln!(
        "deepseek-symbols.jsonl: {} records, unparsed {:?}, events {:?}",
        replay.records, replay.unparsed, replay.counts
    );
    assert!(replay.unparsed.is_empty(), "{:?}", replay.unparsed);
    assert_eq!(replay.records, 36);
    assert_eq!(count_of(&replay, "response.output_text.delta"), 216);
    assert_eq!(count_of(&replay, "response.completed"), 36);
    // Nothing else is proven by the archive: no tool, item or reasoning event.
    assert_eq!(replay.counts.len(), 2);

    let by_kind = |kind: &str| -> Vec<&String> {
        replay
            .texts
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, text)| text)
            .collect()
    };
    let lines = by_kind("lines");
    let macros = by_kind("macro");
    let symbols = by_kind("symbols");
    assert_eq!((lines.len(), macros.len(), symbols.len()), (12, 12, 12));
    assert!(lines.iter().all(|text| *text == "C 1 2;S hello;"));
    assert!(macros.iter().all(|text| *text == "A 1;A 2;"));
    assert!(symbols.iter().all(|text| *text == "12"));
    // The usage of every completion is the usage the archive recorded.
    let (input, output): (Vec<u64>, Vec<u64>) = replay.usages.iter().cloned().unzip();
    assert!(input.iter().all(|tokens| [77, 90, 88].contains(tokens)));
    assert!(output.iter().all(|tokens| [9, 8, 1].contains(tokens)));
    assert_eq!(input.iter().sum::<u64>(), 12 * (77 + 90 + 88));
}

#[test]
fn archive_pilot_replay_counts_events() {
    let replay = replay_archive("deepseek-symbols-pilot.jsonl");
    eprintln!(
        "deepseek-symbols-pilot.jsonl: {} records, unparsed {:?}, events {:?}",
        replay.records, replay.unparsed, replay.counts
    );
    assert!(replay.unparsed.is_empty(), "{:?}", replay.unparsed);
    assert_eq!(replay.records, 17);
    assert_eq!(count_of(&replay, "response.output_text.delta"), 15);
    assert_eq!(count_of(&replay, "response.completed"), 17);
    // Five lines and six macro trials produced no text at all, two symbol
    // trials neither: thirteen records without any delta.
    let silent = replay
        .texts
        .iter()
        .filter(|(_, text)| text.is_empty())
        .count();
    assert_eq!(silent, 13);
    assert_eq!(
        replay
            .texts
            .iter()
            .filter(|(kind, _)| kind == "lines")
            .count(),
        5
    );
    assert_eq!(
        replay
            .texts
            .iter()
            .filter(|(kind, _)| kind == "macro")
            .count(),
        6
    );
    assert_eq!(
        replay
            .texts
            .iter()
            .filter(|(kind, _)| kind == "symbols")
            .count(),
        6
    );
    assert!(
        replay
            .usages
            .iter()
            .all(|(input, output)| *input > 0 && *output > 0)
    );
}

#[test]
fn archive_records_that_cannot_be_rebuilt_say_why() {
    assert!(
        archive_record_to_sse(&json!({}))
            .unwrap_err()
            .contains("deltas")
    );
    assert!(
        archive_record_to_sse(&json!({"deltas": []}))
            .unwrap_err()
            .contains("input_tokens")
    );
    assert!(
        archive_record_to_sse(
            &json!({"deltas": [[1]], "input_tokens": 1, "output_tokens": 1, "done_us": 1})
        )
        .unwrap_err()
        .contains("delta 0")
    );
    assert!(
        archive_record_to_sse(
            &json!({"deltas": [[1, 2]], "input_tokens": 1, "output_tokens": 1, "done_us": 1})
        )
        .unwrap_err()
        .contains("delta 0")
    );
    let stream = archive_record_to_sse(&json!({
        "deltas": [[10, "C"], [20, " 1"]], "input_tokens": 77, "output_tokens": 9, "done_us": 30
    }))
    .unwrap();
    let (events, report) = run_pump(stream.as_bytes());
    assert_eq!(texts(&events), ["C", " 1"]);
    assert_eq!(usage_of(events.last().unwrap()), (77, 9));
    assert_eq!(report.counts["response.output_text.delta"], 2);
}

// ---------------------------------------------------------------------------
// Documentation
// ---------------------------------------------------------------------------

/// Payload that exercises one event name in the documented table.
fn probe(name: &str) -> Value {
    let mut data = json!({ "type": name });
    match name {
        "response.output_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_text.delta" => data["delta"] = json!("x"),
        "response.output_item.added" | "response.output_item.done" => {
            data["output_index"] = json!(0);
            data["item"] = json!({
                "id": "fc_d", "type": "function_call", "call_id": "call_d", "name": "tg", "arguments": "{}"
            });
        }
        "response.function_call_arguments.delta" => {
            data["item_id"] = json!("fc_d");
            data["output_index"] = json!(0);
            data["delta"] = json!("{");
        }
        "response.function_call_arguments.done" => {
            data["item_id"] = json!("fc_d");
            data["output_index"] = json!(0);
            data["name"] = json!("tg");
            data["arguments"] = json!("{}");
        }
        "response.completed" => {
            data["response"] =
                json!({"status": "completed", "usage": {"input_tokens": 1, "output_tokens": 2}});
        }
        "response.failed" => data["response"] = json!({"error": {"message": "x"}}),
        "response.incomplete" => {
            data["response"] = json!({"incomplete_details": {"reason": "x"}});
        }
        "error" => data["message"] = json!("x"),
        _ => {}
    }
    data
}

fn backticked(cell: &str) -> Vec<String> {
    cell.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// Frames that exercise one event name in the documented table. Argument
/// events need the item they belong to, so the frame before them announces
/// it, as a real stream does.
fn probe_frames(name: &str) -> Vec<SseFrame> {
    if name == "[DONE]" {
        return vec![SseFrame {
            event: "message".into(),
            data: "[DONE]".into(),
            id: None,
        }];
    }
    let mut frames = Vec::new();
    if name.starts_with("response.function_call_arguments.") {
        frames.push(SseFrame {
            event: "response.output_item.added".into(),
            data: json!({
                "type": "response.output_item.added", "output_index": 0,
                "item": {"id": "fc_d", "type": "function_call", "call_id": "call_d", "name": "tg", "arguments": ""}
            })
            .to_string(),
            id: None,
        });
    }
    frames.push(SseFrame {
        event: name.to_owned(),
        data: probe(name).to_string(),
        id: None,
    });
    frames
}

#[test]
fn documented_event_table_matches_the_mapper_and_the_archive() {
    let path = format!("{}/../docs/TRANSPORT.md", env!("CARGO_MANIFEST_DIR"));
    let doc = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    let mut rows = Vec::new();
    let mut in_table = false;
    for line in doc.lines() {
        if line.starts_with("## ") {
            in_table = line.contains("事件表");
            continue;
        }
        if in_table && line.starts_with("| `") {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            assert!(cells.len() >= 5, "malformed row: {line}");
            let mut names = backticked(cells[1]);
            assert_eq!(names.len(), 1, "one event per row: {line}");
            rows.push((names.remove(0), cells[2].to_owned(), cells[3].to_owned()));
        }
    }
    assert!(rows.len() >= 12, "event table has {} rows", rows.len());

    let mut replay = replay_archive("deepseek-symbols.jsonl");
    let pilot = replay_archive("deepseek-symbols-pilot.jsonl");
    for (name, count) in &pilot.counts {
        *replay.counts.entry(name.clone()).or_default() += count;
    }

    let mut typed = BTreeSet::new();
    for (name, mapping, class) in &rows {
        let mut mapper = ResponseMapper::new();
        let mut out = Vec::new();
        let mut status = None;
        for frame in probe_frames(name) {
            out.clear();
            status = Some(mapper.map(&frame, &mut out));
        }
        let status = status.expect("at least one frame");
        let got: Vec<String> = out.iter().map(|event| event.kind().to_owned()).collect();
        let expected = backticked(mapping);
        if name == "[DONE]" {
            assert!(expected.is_empty(), "[DONE] maps to the end of the stream");
            assert_eq!(status, MapStatus::Done);
            assert!(got.is_empty());
        } else {
            assert_eq!(got, expected, "{name}");
            assert_eq!(
                status == MapStatus::Terminal,
                name.ends_with(".completed")
                    || name.ends_with(".failed")
                    || name.ends_with(".incomplete")
                    || name == "error",
                "{name}"
            );
        }
        match class.as_str() {
            "已验证" => assert!(
                count_of(&replay, name) > 0,
                "{name} is marked verified but the archive has none"
            ),
            "按文档推断" | "未知" => {
                assert_eq!(
                    count_of(&replay, name),
                    0,
                    "{name} is marked {class} but appears in the archive"
                );
            }
            other => panic!("unknown class {other} for {name}"),
        }
        if !expected.is_empty() && expected != ["Other"] {
            typed.insert(name.clone());
        }
    }
    let mapped: BTreeSet<String> = MAPPED_EVENTS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(
        typed, mapped,
        "every mapped event is documented, and nothing else is"
    );
    // The archive proves exactly two event names.
    let verified: Vec<&String> = rows
        .iter()
        .filter(|(_, _, class)| class == "已验证")
        .map(|(name, _, _)| name)
        .collect();
    assert_eq!(
        verified,
        ["response.output_text.delta", "response.completed"]
    );
}

#[test]
fn documented_test_counts_match_the_test_file() {
    // Documented category -> section banner of this file.
    const CATEGORIES: &[(&str, &str)] = &[
        ("SSE 解析与映射", "SSE parsing and Responses mapping"),
        ("逐字节切分", "Chunk boundaries"),
        ("请求体", "Request construction"),
        ("lane 与复用", "Lanes, cancellation and the credential"),
        ("取消", "Cancellation"),
        ("脚本化传输", "Scripted transport"),
        ("归档回放", "Archive replay"),
        ("文档一致性", "Documentation"),
    ];
    let source =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/transport.rs"))
            .expect("test source");
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut section: Option<String> = None;
    let mut gated = 0;
    for (index, line) in lines.iter().enumerate() {
        if index > 0
            && index + 1 < lines.len()
            && line.starts_with("// ")
            && lines[index - 1].starts_with("// ---")
            && lines[index + 1].starts_with("// ---")
        {
            let title = line[3..].to_owned();
            counts.entry(title.clone()).or_default();
            section = Some(title);
        }
        if *line == "#[test]" {
            let section = section.as_deref().expect("a test outside every section");
            *counts.get_mut(section).expect("known section") += 1;
        }
        if *line == "#[cfg(feature = \"ureq\")]" {
            gated += 1;
        }
    }
    let total: usize = counts.values().sum();

    let path = format!("{}/../docs/TRANSPORT.md", env!("CARGO_MANIFEST_DIR"));
    let doc = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"));
    let mut documented: BTreeMap<String, usize> = BTreeMap::new();
    let mut documented_total = None;
    let mut in_section = false;
    for line in doc.lines() {
        if line.starts_with("## ") {
            in_section = line.contains("测试与夹具");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(at) = line.find("共 ")
            && let Some(end) = line[at..].find(" 个测试")
            && let Ok(number) = line[at + "共 ".len()..at + end].parse::<usize>()
        {
            documented_total = Some(number);
        }
        if line.starts_with("| ") {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.len() == 4
                && let Ok(number) = cells[2].parse::<usize>()
            {
                documented.insert(cells[1].to_owned(), number);
            }
        }
    }
    assert_eq!(documented_total, Some(total), "documented total");
    let expected: BTreeMap<String, usize> = CATEGORIES
        .iter()
        .map(|(category, section)| {
            (
                (*category).to_owned(),
                *counts
                    .get(*section)
                    .unwrap_or_else(|| panic!("no section {section}")),
            )
        })
        .collect();
    assert_eq!(documented, expected, "documented categories");
    assert_eq!(gated, 1, "one test is gated on the ureq feature");
    assert!(
        doc.contains(&format!("关闭 `ureq` 后 {} 个", total - gated)),
        "documented count without ureq"
    );
}
