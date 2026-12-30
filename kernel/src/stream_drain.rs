//! Bounded drain of one model stream's event queue.
//!
//! A model round takes events from its transport queue and hands each one to
//! its protocol parser. Taking a single event per host step leaves a sealed
//! instruction waiting behind every reasoning fragment that was queued before
//! it. This module takes as many events as its bounds allow and returns the
//! moment the parser seals an instruction, so that the host dispatches it in
//! the same step.
//!
//! The drain never parses and never decides what a sealed instruction is. The
//! host's sink feeds each event to the existing parser and reports a
//! [`Signal`]; the drain only decides how much to take and when to stop.
//!
//! Layout:
//!
//! * [`Source`] — the queue of one stream, as the host adapts it.
//! * [`Signal`], [`Sealed`] — what the sink made of one event.
//! * [`DrainLimits`], [`Limit`] — the bounds of one call.
//! * [`DrainBatch`] — what one call took and why it stopped.
//! * [`StreamDrain`] — per-stream state: event ordinals, the close flag, the
//!   waker and the clock.
//! * [`ChannelSource`] — an adapter for an `mpsc` receiver with the
//!   producer's own backlog counter.
//! * [`event_bytes`] — the payload size the byte bound counts.
//! * [`testing`] — an in-memory queue and a clock that moves by hand.
//!
//! Owned by task T-DRAIN (P0-D). See `docs/STREAM-DRAIN.md`.

use crate::host::payload_budget::{HostAcceptedPayloadBudget, PayloadBudgetRefusal, PayloadPool};
use crate::transport::{TransportEvent, event_payload_size};
use serde_json::Value;
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
    time::Instant,
};

/// The producer of a queue is gone: no further event can arrive.
///
/// Distinct from an empty queue, which only says that nothing is queued right
/// now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Closed;

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the event queue is closed")
    }
}

impl std::error::Error for Closed {}

/// The event queue of one model stream, as the host adapts it.
///
/// Events are taken in arrival order. `len` and `overflowed` are reports for
/// the batch; only `try_recv` decides whether an event can be taken.
pub trait Source {
    /// The next queued event.
    ///
    /// `Ok(None)` is an empty queue that is still open; `Err(Closed)` is a
    /// queue whose producer is gone. A closed queue yields the events it
    /// still holds and reports `Closed` once it is empty.
    fn try_recv(&mut self) -> Result<Option<TransportEvent>, Closed>;

    /// Events queued and not taken yet. An estimate that is never too low is
    /// enough: a count that runs ahead of the queue only makes the next call
    /// find it empty.
    fn len(&self) -> usize;

    /// Whether the queue dropped an event because it was full. A stream that
    /// lost an event can no longer be trusted to be complete; what that means
    /// for the round is the host's decision.
    fn overflowed(&self) -> bool {
        false
    }

    /// Whether the Host-wide normal-model accepted payload budget refused the
    /// next event for this source (distinct from upstream queue overflow).
    fn budget_exceeded(&self) -> bool {
        false
    }

    /// The typed accepted-payload refusal behind `budget_exceeded`, when the
    /// source knows which bound refused.
    fn budget_refusal(&self) -> Option<PayloadBudgetRefusal> {
        None
    }

    /// Whether nothing is queued.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What the host's sink made of one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// Nothing is sealed. The stream goes on.
    Continue,
    /// The event sealed at least one complete instruction. The drain returns
    /// at once, so that the host dispatches it in this step.
    Sealed(Sealed),
    /// The stream reached its terminal state: the model is done.
    Terminal,
    /// The transport failed or the parser rejected the event.
    Failed,
    /// The host aborted the round: a cancellation, an emergency stop, a lost
    /// turn.
    Aborted,
}

/// The instruction whose sealing ended a batch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sealed {
    /// Ordinal of the event that sealed it: the number the drain passed to
    /// the sink with that event.
    pub event_seq: u64,
    /// The sequence the parser gave the first intent the event sealed.
    pub intent_seq: u64,
    /// How many intents the event sealed. At least one.
    pub intents: usize,
    /// The provider's call id, when the protocol names one.
    pub call_id: Option<String>,
}

impl Sealed {
    /// One intent, numbered `intent_seq`, sealed by event `event_seq`.
    pub fn new(event_seq: u64, intent_seq: u64) -> Self {
        Self {
            event_seq,
            intent_seq,
            intents: 1,
            call_id: None,
        }
    }

    /// The call the instruction belongs to.
    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    /// How many intents the sealing event carried. Zero counts as one.
    pub fn with_intents(mut self, intents: usize) -> Self {
        self.intents = intents.max(1);
        self
    }
}

/// The bounds of one drain call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainLimits {
    /// Events one call may take.
    pub max_events: usize,
    /// Payload bytes one call may take, as [`event_bytes`] counts them.
    pub max_bytes: usize,
    /// Microseconds one call may spend, measured from the `now` it is given.
    pub max_time_us: u64,
}

impl DrainLimits {
    /// No bound: a call ends only at a sealed instruction, an empty queue, a
    /// terminal state or a closed source.
    pub const UNLIMITED: Self = Self {
        max_events: usize::MAX,
        max_bytes: usize::MAX,
        max_time_us: u64::MAX,
    };

    /// The bounds this module recommends for one host step: 256 events, 1 MiB
    /// of payload and 2 ms. `docs/STREAM-DRAIN.md` section 4 explains them.
    pub const RECOMMENDED: Self = Self {
        max_events: 256,
        max_bytes: 1 << 20,
        max_time_us: 2_000,
    };

    /// Three bounds, in the order they are checked: events, bytes, time.
    pub const fn new(max_events: usize, max_bytes: usize, max_time_us: u64) -> Self {
        Self {
            max_events,
            max_bytes,
            max_time_us,
        }
    }
}

impl Default for DrainLimits {
    fn default() -> Self {
        Self::RECOMMENDED
    }
}

/// The bound that ended a batch while events were still queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// `DrainLimits::max_events`.
    Events,
    /// `DrainLimits::max_bytes`.
    Bytes,
    /// `DrainLimits::max_time_us`.
    Time,
}

/// What one drain call took and why it stopped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[must_use = "the batch says what was taken and why the drain stopped"]
pub struct DrainBatch {
    /// Events this call took and handed to the sink, in order.
    pub events: usize,
    /// Payload bytes of those events, as [`event_bytes`] counts them.
    pub bytes: usize,
    /// The instruction whose sealing ended the call, when one did.
    pub sealed: Option<Sealed>,
    /// The sink reported the stream's terminal state.
    pub terminal: bool,
    /// The sink reported a failure.
    pub failed: bool,
    /// The sink reported an abort.
    pub aborted: bool,
    /// The source is closed: no further event can arrive.
    pub closed: bool,
    /// Events left in the source's queue.
    pub backlog: usize,
    /// The source reports that it dropped events.
    pub overflowed: bool,
    /// The Host-wide normal-model accepted payload budget refused the next
    /// event; the source is closed for this drain without delivering it.
    pub budget_exceeded: bool,
    /// The typed refusal behind `budget_exceeded`; `None` for sources that
    /// only report the flag.
    pub budget_refusal: Option<PayloadBudgetRefusal>,
    /// The bound that ended the call while events were still queued.
    pub truncated_by: Option<Limit>,
    /// Ordinal of the last event of the batch in this stream; 0 when the
    /// batch is empty.
    pub last_seq: u64,
    /// Microseconds from the `now` the call was given to its end.
    pub elapsed_us: u64,
}

impl DrainBatch {
    /// Whether the source still has events to take.
    pub fn has_more(&self) -> bool {
        self.backlog > 0
    }

    /// Whether the stream is over for the host: terminal, failed, aborted or
    /// closed.
    pub fn ended(&self) -> bool {
        self.terminal || self.failed || self.aborted || self.closed
    }

    /// Whether a bound ended the call with events left.
    pub fn truncated(&self) -> bool {
        self.truncated_by.is_some()
    }
}

/// The drain of one model stream.
///
/// One drain belongs to one source for the whole stream: it numbers the
/// events, remembers that the source closed and wakes the host once when it
/// does. It is used by the single writer of the stream and needs no locking.
pub struct StreamDrain {
    waker: Box<dyn FnMut() + Send>,
    clock: Box<dyn FnMut() -> u64 + Send>,
    seq: u64,
    closed: bool,
}

impl StreamDrain {
    /// A drain that wakes `waker` when the source closes and reads the time
    /// from a monotonic clock of its own.
    pub fn new(waker: impl FnMut() + Send + 'static) -> Self {
        let origin = Instant::now();
        Self::with_clock(waker, move || {
            u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX)
        })
    }

    /// A drain that reads the time from `clock`: microseconds on the same
    /// base as the `now` passed to [`drain`](Self::drain). A host that
    /// injects its step time and wants the time bound to stay inert passes a
    /// clock that always returns that time.
    pub fn with_clock(
        waker: impl FnMut() + Send + 'static,
        clock: impl FnMut() -> u64 + Send + 'static,
    ) -> Self {
        Self {
            waker: Box::new(waker),
            clock: Box::new(clock),
            seq: 0,
            closed: false,
        }
    }

    /// Ordinal of the last event handed to the sink.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether the source was seen closed. A closed drain takes nothing.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// A reading of the drain's own clock, on the same base as the `now`
    /// [`drain`](Self::drain) takes.
    pub fn now_us(&mut self) -> u64 {
        (self.clock)()
    }

    /// Takes events from `source` and hands each one to `sink`, in order and
    /// exactly once, until one of these stops the call:
    ///
    /// * the sink reports [`Signal::Sealed`], [`Signal::Terminal`],
    ///   [`Signal::Failed`] or [`Signal::Aborted`];
    /// * a bound of `limits` is reached and events are still queued;
    /// * the queue is empty;
    /// * the source is closed.
    ///
    /// A call that finds an event queued always takes at least one: the
    /// bounds apply from the second event on, so that no bound can stall a
    /// stream. Nothing is ever dropped. A sealed instruction is never stepped
    /// over: unsealed argument fragments stay in the sink's parser and the
    /// next call continues with them.
    ///
    /// `sink` receives the event's ordinal in this stream, starting at 1 and
    /// increasing by one for every event taken, which is the sequence a
    /// protocol parser expects beside an event.
    ///
    /// `now` is the host's clock reading at the start of the call, on the
    /// same base as the drain's clock; the time bound is measured from it.
    pub fn drain<S, F>(
        &mut self,
        source: &mut S,
        mut sink: F,
        limits: DrainLimits,
        now: u64,
    ) -> DrainBatch
    where
        S: Source + ?Sized,
        F: FnMut(u64, TransportEvent) -> Signal,
    {
        let mut batch = DrainBatch::default();
        if self.closed {
            // Already reported: nothing can arrive and the waker has run.
            batch.closed = true;
            batch.backlog = source.len();
            batch.overflowed = source.overflowed();
            batch.budget_exceeded = source.budget_exceeded();
            batch.budget_refusal = source.budget_refusal();
            return batch;
        }
        let mut hit: Option<Limit> = None;
        loop {
            if batch.events > 0 {
                if batch.events >= limits.max_events {
                    hit = Some(Limit::Events);
                    break;
                }
                if batch.bytes >= limits.max_bytes {
                    hit = Some(Limit::Bytes);
                    break;
                }
                if limits.max_time_us != u64::MAX && self.elapsed(now) >= limits.max_time_us {
                    hit = Some(Limit::Time);
                    break;
                }
            }
            match source.try_recv() {
                Ok(Some(event)) => {
                    let bytes = event_bytes(&event);
                    self.seq += 1;
                    batch.events += 1;
                    batch.bytes = batch.bytes.saturating_add(bytes);
                    batch.last_seq = self.seq;
                    match sink(self.seq, event) {
                        Signal::Continue => {}
                        Signal::Sealed(sealed) => {
                            batch.sealed = Some(sealed);
                            break;
                        }
                        Signal::Terminal => {
                            batch.terminal = true;
                            break;
                        }
                        Signal::Failed => {
                            batch.failed = true;
                            break;
                        }
                        Signal::Aborted => {
                            batch.aborted = true;
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(Closed) => {
                    // A stream that is over has to settle even when its queue
                    // is empty and no further wake is coming.
                    self.closed = true;
                    batch.closed = true;
                    (self.waker)();
                    break;
                }
            }
        }
        batch.backlog = source.len();
        batch.overflowed = source.overflowed();
        batch.budget_exceeded = source.budget_exceeded();
        batch.budget_refusal = source.budget_refusal();
        // A bound truncated the call only when something was left to take.
        batch.truncated_by = hit.filter(|_| batch.backlog > 0);
        batch.elapsed_us = self.elapsed(now);
        batch
    }

    fn elapsed(&mut self, now: u64) -> u64 {
        (self.clock)().saturating_sub(now)
    }
}

impl fmt::Debug for StreamDrain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamDrain")
            .field("seq", &self.seq)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

/// A [`Source`] over an `mpsc` receiver and the producer's own backlog
/// counter — the shape a forwarding thread already has.
///
/// The producer counts an event before it sends it and this source uncounts
/// it when it takes it, so the counter the host reads for its own scheduling
/// stays the number of events the round has not taken.
pub struct ChannelSource {
    rx: Receiver<TransportEvent>,
    backlog: Arc<AtomicUsize>,
    overflow: Option<Arc<AtomicBool>>,
    queued_bytes: Option<Arc<AtomicU64>>,
    /// Per-Host accepted-payload ledger shared across streams; this source
    /// charges the normal pool.
    payload_budget: Option<Arc<HostAcceptedPayloadBudget>>,
    budget_reserved: u64,
    budget_exceeded: bool,
    budget_refusal: Option<PayloadBudgetRefusal>,
}

impl ChannelSource {
    /// The receiver of the stream and the counter its producer increments
    /// before every send.
    pub fn new(rx: Receiver<TransportEvent>, backlog: Arc<AtomicUsize>) -> Self {
        Self {
            rx,
            backlog,
            overflow: None,
            queued_bytes: None,
            payload_budget: None,
            budget_reserved: 0,
            budget_exceeded: false,
            budget_refusal: None,
        }
    }

    /// The same, with the flag a producer sets when its queue dropped an
    /// event.
    pub fn with_overflow(
        rx: Receiver<TransportEvent>,
        backlog: Arc<AtomicUsize>,
        overflow: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx,
            backlog,
            overflow: Some(overflow),
            queued_bytes: None,
            payload_budget: None,
            budget_reserved: 0,
            budget_exceeded: false,
            budget_refusal: None,
        }
    }

    /// Normal bounded EventSink adapter: same backlog/overflow flags plus the
    /// bounded queue's payload-byte reservation counter. Each event taken by
    /// the drain releases exactly its `event_payload_size` bytes.
    pub fn with_bounded_accounting(
        rx: Receiver<TransportEvent>,
        backlog: Arc<AtomicUsize>,
        overflow: Arc<AtomicBool>,
        queued_bytes: Arc<AtomicU64>,
    ) -> Self {
        Self { rx, backlog, overflow: Some(overflow), queued_bytes: Some(queued_bytes), payload_budget: None, budget_reserved: 0, budget_exceeded: false, budget_refusal: None }
    }

    /// Normal bounded EventSink adapter plus a shared per-Host accepted payload
    /// ledger. Every event actually taken is charged by its exact payload size
    /// to the normal pool and the Host total in one ledger step; if it would
    /// cross either bound, that event is not delivered, the source closes for
    /// this drain, `budget_exceeded=true` and `budget_refusal` carries the
    /// typed scope/limit. Reservations stay charged until the Host releases
    /// them at stream end/abort via `take_budget_reserved`.
    pub fn with_global_payload_budget(
        rx: Receiver<TransportEvent>,
        backlog: Arc<AtomicUsize>,
        overflow: Arc<AtomicBool>,
        queued_bytes: Arc<AtomicU64>,
        payload_budget: Arc<HostAcceptedPayloadBudget>,
    ) -> Self {
        Self { rx, backlog, overflow: Some(overflow), queued_bytes: Some(queued_bytes), payload_budget: Some(payload_budget), budget_reserved: 0, budget_exceeded: false, budget_refusal: None }
    }

    /// Bytes successfully reserved against the shared Host normal payload pool
    /// by this source and not yet returned by `take_budget_reserved`.
    pub fn budget_reserved(&self) -> u64 { self.budget_reserved }

    /// The typed scope/limit of the accepted-payload refusal that closed this
    /// source, once one happened.
    pub fn budget_refusal(&self) -> Option<PayloadBudgetRefusal> { self.budget_refusal }

    /// Take this stream's reservation for releasing exactly once when its model
    /// stream terminates, fails, is cancelled/times out or is cleaned up.
    pub fn take_budget_reserved(&mut self) -> u64 { std::mem::take(&mut self.budget_reserved) }
}

impl Source for ChannelSource {
    fn try_recv(&mut self) -> Result<Option<TransportEvent>, Closed> {
        match self.rx.try_recv() {
            Ok(event) => {
                uncount(&self.backlog);
                let bytes = event_payload_size(&event);
                if let Some(queued) = &self.queued_bytes {
                    queued.fetch_sub(bytes, Ordering::SeqCst);
                }
                if let Some(budget) = &self.payload_budget {
                    match budget.try_charge(PayloadPool::Normal, bytes) {
                        Ok(()) => {
                            self.budget_reserved = self.budget_reserved.saturating_add(bytes);
                        }
                        Err(refusal) => {
                            self.budget_exceeded = true;
                            self.budget_refusal = Some(refusal);
                            return Err(Closed);
                        }
                    }
                }
                Ok(Some(event))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(Closed),
        }
    }

    fn len(&self) -> usize {
        self.backlog.load(Ordering::SeqCst)
    }

    fn overflowed(&self) -> bool {
        self.overflow
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn budget_exceeded(&self) -> bool { self.budget_exceeded }

    fn budget_refusal(&self) -> Option<PayloadBudgetRefusal> { self.budget_refusal }
}

/// Takes one event off a backlog counter, never below zero: a counter its
/// producer does not maintain must not wrap into a backlog that never drains.
fn uncount(backlog: &AtomicUsize) {
    let mut queued = backlog.load(Ordering::SeqCst);
    while queued > 0 {
        match backlog.compare_exchange_weak(
            queued,
            queued - 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return,
            Err(actual) => queued = actual,
        }
    }
}

/// Width a number counts for in [`event_bytes`].
const NUMBER_BYTES: usize = 8;

/// Payload bytes of one event: an estimate that allocates nothing.
///
/// Strings count their bytes. A JSON value counts its strings, its keys and a
/// fixed width per number or boolean. This is not the wire size; it bounds the
/// work one batch can carry. A value parsed from a stream is at most 128
/// levels deep, which is what bounds the walk.
pub fn event_bytes(event: &TransportEvent) -> usize {
    match event {
        TransportEvent::TextDelta(text) | TransportEvent::ReasoningDelta(text) => text.len(),
        TransportEvent::ItemAdded(item) | TransportEvent::ItemDone(item) => value_bytes(item),
        TransportEvent::FunctionArgsDelta { call_id, delta } => call_id.len() + delta.len(),
        TransportEvent::FunctionArgsDone {
            call_id,
            name,
            arguments,
        } => call_id.len() + name.len() + arguments.len(),
        TransportEvent::Completed { usage } => usage.as_ref().map_or(0, value_bytes),
        TransportEvent::Failed { error } => error.len(),
        TransportEvent::Cancelled => 0,
        TransportEvent::Other { event, data } => event.len() + value_bytes(data),
    }
}

fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => NUMBER_BYTES,
        Value::String(text) => text.len(),
        Value::Array(items) => items
            .iter()
            .fold(0, |sum, item| sum.saturating_add(value_bytes(item))),
        Value::Object(map) => map.iter().fold(0, |sum, (key, value)| {
            sum.saturating_add(key.len())
                .saturating_add(value_bytes(value))
        }),
    }
}

/// Doubles for tests, examples and benches: an in-memory queue and a clock
/// that moves by hand.
pub mod testing {
    use super::{Closed, Source, TransportEvent};
    use std::{
        collections::VecDeque,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };

    /// A queue that holds its events in memory.
    #[derive(Debug, Default)]
    pub struct QueueSource {
        queue: VecDeque<TransportEvent>,
        capacity: Option<usize>,
        closed: bool,
        overflowed: bool,
        dropped: usize,
    }

    impl QueueSource {
        /// A queue that takes every event.
        pub fn new() -> Self {
            Self::default()
        }

        /// A queue of `capacity` events. An event pushed into a full queue is
        /// dropped and the overflow is marked, like a lossy bounded queue.
        pub fn bounded(capacity: usize) -> Self {
            Self {
                capacity: Some(capacity),
                ..Self::default()
            }
        }

        /// Queues one event. `false` when a bounded queue was full: the event
        /// was dropped.
        pub fn push(&mut self, event: TransportEvent) -> bool {
            if self
                .capacity
                .is_some_and(|capacity| self.queue.len() >= capacity)
            {
                self.overflowed = true;
                self.dropped += 1;
                return false;
            }
            self.queue.push_back(event);
            true
        }

        /// Queues every event of an iterator, in order.
        pub fn push_all(&mut self, events: impl IntoIterator<Item = TransportEvent>) {
            for event in events {
                self.push(event);
            }
        }

        /// Closes the queue. Events already queued can still be taken.
        pub fn close(&mut self) {
            self.closed = true;
        }

        /// Events a full bounded queue dropped.
        pub fn dropped(&self) -> usize {
            self.dropped
        }
    }

    impl Source for QueueSource {
        fn try_recv(&mut self) -> Result<Option<TransportEvent>, Closed> {
            match self.queue.pop_front() {
                Some(event) => Ok(Some(event)),
                None if self.closed => Err(Closed),
                None => Ok(None),
            }
        }

        fn len(&self) -> usize {
            self.queue.len()
        }

        fn overflowed(&self) -> bool {
            self.overflowed
        }
    }

    /// A clock that only moves when it is told to, in microseconds.
    #[derive(Debug, Default)]
    pub struct ManualClock {
        now: Arc<AtomicU64>,
    }

    impl ManualClock {
        /// A clock that reads `start_us`.
        pub fn new(start_us: u64) -> Self {
            Self {
                now: Arc::new(AtomicU64::new(start_us)),
            }
        }

        /// The current reading.
        pub fn now(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        /// Sets the reading.
        pub fn set(&self, now_us: u64) {
            self.now.store(now_us, Ordering::SeqCst);
        }

        /// Advances the reading by `delta_us` and returns the new one.
        pub fn advance(&self, delta_us: u64) -> u64 {
            self.now
                .fetch_add(delta_us, Ordering::SeqCst)
                .wrapping_add(delta_us)
        }

        /// A reader for [`StreamDrain::with_clock`](super::StreamDrain::with_clock).
        pub fn reader(&self) -> impl FnMut() -> u64 + Send + 'static {
            let now = self.now.clone();
            move || now.load(Ordering::SeqCst)
        }
    }
}
