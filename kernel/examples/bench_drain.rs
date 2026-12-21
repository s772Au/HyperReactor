//! Module-level micro-benchmark of the bounded stream drain: no model, no
//! network, no device.
//!
//! A sample is the time from the start of a `StreamDrain::drain` call to the
//! return of the batch that carries the sealed action. The queue already
//! holds the whole backlog when the call starts: N reasoning fragments
//! followed by one event that seals a click. Filling the queue, building the
//! parser and checking the result are outside the timed section.
//!
//! With the recommended bounds and a live clock a stall of the machine can
//! let the time bound cut a batch short; the sample then includes the calls
//! that follow, and the row says how often that happened.
//!
//! The sink is the real `host::parser::Parser` of the Functions protocol, fed
//! through the same mapping the host uses. What the host does after a seal —
//! enqueueing the intent in the kernel and dispatching effects — is not part
//! of these numbers, and neither is the cost of a host step around the call.
//!
//! Run: `cargo run --offline --release --all-features --example bench_drain`

use hyperreactor_kernel::{
    host::parser::{Event as ParseEvent, Parser},
    inference::Protocol,
    stream_drain::{
        DrainLimits, Sealed, Signal, StreamDrain,
        testing::{ManualClock, QueueSource},
    },
    transport::TransportEvent,
};
use std::{hint::black_box, time::Instant};

const WARMUP: usize = 500;
const SAMPLES: usize = 20_000;
/// The scenario the audit measured: a complete action behind 32 fragments.
const HEADLINE: usize = 32;
/// Check line of the task: the P50 of the 32-fragment scenario, in
/// microseconds (0.5 ms).
const CHECK_LINE_US: f64 = 500.0;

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

fn reasoning(index: usize) -> TransportEvent {
    TransportEvent::ReasoningDelta(format!("thinking about step {index}"))
}

/// A sealed click: the tool call of the unified command mode.
fn click(call_id: &str, x: i32, y: i32) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: "click".to_owned(),
        arguments: format!(r#"{{"x":{x},"y":{y}}}"#),
    }
}

/// `fragments` reasoning fragments followed by one sealing event.
fn backlog(fragments: usize) -> Vec<TransportEvent> {
    (0..fragments)
        .map(reasoning)
        .chain(std::iter::once(click("call-1", 10, 20)))
        .collect()
}

/// One row of the result table.
struct Row {
    label: String,
    events: usize,
    samples: Vec<u64>,
    /// Samples that needed more than one call.
    split: usize,
}

impl Row {
    fn new(label: impl Into<String>, events: usize) -> Self {
        Self {
            label: label.into(),
            events,
            samples: Vec::with_capacity(SAMPLES),
            split: 0,
        }
    }

    /// Nearest-rank percentile, in microseconds.
    fn quantile_us(&self, percent: usize) -> f64 {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let count = samples.len();
        samples[(percent * count).div_ceil(100).max(1) - 1] as f64 / 1000.0
    }

    fn print(&self) {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let count = samples.len();
        let max_us = samples.last().map_or(0.0, |ns| *ns as f64 / 1000.0);
        println!(
            "{:<34} {:>8} {:>7} {:>7} {:>11.3} {:>11.3} {:>11.3} {:>11.3}",
            self.label,
            count,
            self.events,
            self.split,
            self.quantile_us(50),
            self.quantile_us(95),
            self.quantile_us(99),
            max_us
        );
    }
}

/// From the start of the drain to the batch that carries the sealed action,
/// with the bounds of `limits` and the clock of `drain`.
fn to_the_seal(label: &str, fragments: usize, limits: DrainLimits, mut drain: StreamDrain) -> Row {
    let events = backlog(fragments);
    let mut row = Row::new(label, fragments + 1);
    for index in 0..WARMUP + SAMPLES {
        let mut source = QueueSource::new();
        source.push_all(events.iter().cloned());
        let mut parser = Parser::new(Protocol::Functions);
        let mut sealed = 0usize;
        let mut taken = 0usize;
        let mut calls = 0usize;

        let mut now = drain.now_us();
        let start = Instant::now();
        let batch = loop {
            let batch = drain.drain(
                &mut source,
                |seq, event| {
                    let step = parser.feed(seq, &parse_event(&event));
                    sealed += step.intents().len();
                    match step.intents().first() {
                        Some(first) => {
                            let mut seal =
                                Sealed::new(seq, first.seq).with_intents(step.intents().len());
                            if let TransportEvent::FunctionArgsDone { call_id, .. } = &event {
                                seal = seal.with_call_id(call_id.clone());
                            }
                            Signal::Sealed(seal)
                        }
                        None if step.error().is_some() => Signal::Failed,
                        None => Signal::Continue,
                    }
                },
                limits,
                now,
            );
            calls += 1;
            taken += batch.events;
            if batch.sealed.is_some() {
                break batch;
            }
            assert!(
                batch.truncated(),
                "{label}: the batch stopped without a seal and without a bound"
            );
            assert!(calls < 64, "{label}: the drain did not reach the seal");
            now = drain.now_us();
        };
        let elapsed = start.elapsed().as_nanos() as u64;

        black_box(&batch);
        assert_eq!(taken, fragments + 1, "{label}: every event was taken");
        assert_eq!(sealed, 1, "{label}: one instruction was sealed");
        if index >= WARMUP {
            row.samples.push(elapsed);
            if calls > 1 {
                row.split += 1;
            }
        }
    }
    row
}

/// What the host does today: one event per call. A sample is the sum of the
/// `fragments + 1` calls it takes to reach the sealed action, without the
/// host's own per-step work.
fn one_event_per_call(label: &str, fragments: usize) -> Row {
    let events = backlog(fragments);
    let one = DrainLimits::new(1, usize::MAX, u64::MAX);
    let mut drain = StreamDrain::new(|| ());
    let mut row = Row::new(label, fragments + 1);
    for index in 0..WARMUP + SAMPLES {
        let mut source = QueueSource::new();
        source.push_all(events.iter().cloned());
        let mut parser = Parser::new(Protocol::Functions);

        let mut total = 0u64;
        let mut calls = 0usize;
        loop {
            let now = drain.now_us();
            let start = Instant::now();
            let batch = drain.drain(
                &mut source,
                |seq, event| {
                    let step = parser.feed(seq, &parse_event(&event));
                    match step.intents().first() {
                        Some(first) => Signal::Sealed(Sealed::new(seq, first.seq)),
                        None if step.error().is_some() => Signal::Failed,
                        None => Signal::Continue,
                    }
                },
                one,
                now,
            );
            total += start.elapsed().as_nanos() as u64;
            calls += 1;
            if batch.sealed.is_some() {
                break;
            }
        }
        assert_eq!(calls, fragments + 1, "{label}");
        if index >= WARMUP {
            row.samples.push(total);
        }
    }
    row
}

fn machine() -> String {
    let cpu = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown cpu".to_owned());
    let cores = std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_else(|_| "?".to_owned());
    format!(
        "{cpu}; {cores} logical processors; {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}

fn main() {
    let profile = if cfg!(debug_assertions) {
        "dev (unoptimized)"
    } else {
        "release"
    };
    println!("bench_drain: synthetic streams, no model, no network, no device");
    println!("machine: {}", machine());
    println!(
        "profile {profile}; {SAMPLES} samples per row after {WARMUP} warmup rounds; \
         nearest-rank percentiles"
    );
    println!(
        "a sample is the time from the start of the drain to the batch that carries the sealed \
         action; `split` counts the samples that needed more than one call"
    );
    println!(
        "the sink is the real Functions parser; kernel enqueueing, effect dispatch and the \
         host step around a call are not measured"
    );
    println!(
        "{:<34} {:>8} {:>7} {:>7} {:>11} {:>11} {:>11} {:>11}",
        "scenario", "samples", "events", "split", "p50_us", "p95_us", "p99_us", "max_us"
    );
    let mut rows = Vec::new();
    for fragments in [0usize, 1, 8, HEADLINE, 128] {
        rows.push(to_the_seal(
            &format!("drain/backlog-{fragments}"),
            fragments,
            DrainLimits::default(),
            StreamDrain::new(|| ()),
        ));
    }
    // A host that injects its step time keeps the time bound inert, and a
    // clock read becomes an atomic load.
    rows.push(to_the_seal(
        "drain/backlog-32/frozen-clock",
        HEADLINE,
        DrainLimits::default(),
        StreamDrain::with_clock(|| (), ManualClock::new(0).reader()),
    ));
    rows.push(one_event_per_call(
        "one-event-per-call/backlog-32",
        HEADLINE,
    ));
    for row in &rows {
        row.print();
    }

    let headline = rows
        .iter()
        .find(|row| row.label == format!("drain/backlog-{HEADLINE}"))
        .expect("the headline row was measured");
    let p50 = headline.quantile_us(50);
    println!(
        "check line: drain/backlog-{HEADLINE} p50 = {p50:.3} us ({:.4} ms) < {CHECK_LINE_US:.1} us: {}",
        p50 / 1000.0,
        if p50 < CHECK_LINE_US { "met" } else { "NOT met" }
    );
}
