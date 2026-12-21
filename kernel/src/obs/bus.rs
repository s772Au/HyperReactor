//! Bounded, non-blocking event bus.
//!
//! `emit` never waits for a subscriber and never performs I/O: it assigns the
//! next sequence number, appends to a bounded ring (evicting the oldest entry
//! and counting it in `dropped` when full) and wakes sleeping subscribers.
//! Readers pull from the shared ring with a cursor, so every subscriber sees
//! events in strictly increasing `seq` order and memory stays bounded by the
//! ring capacity.

use super::event::{EventKind, ObsEvent};
use crate::Handle;
use serde_json::Value;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Ring capacity used by `EventBus::default`.
pub const DEFAULT_CAPACITY: usize = 4096;

/// Counters describing the current state of a bus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusStats {
    /// Highest sequence number handed out so far (0 when nothing was emitted).
    pub latest_seq: u64,
    /// Events accepted by `emit`.
    pub emitted: u64,
    /// Events evicted from the ring because it was full.
    pub dropped: u64,
    /// Events currently retained.
    pub retained: usize,
    /// Ring capacity.
    pub capacity: usize,
}

#[derive(Debug)]
struct State {
    ring: VecDeque<ObsEvent>,
    capacity: usize,
    latest: u64,
    emitted: u64,
    dropped: u64,
}

impl State {
    fn stats(&self) -> BusStats {
        BusStats {
            latest_seq: self.latest,
            emitted: self.emitted,
            dropped: self.dropped,
            retained: self.ring.len(),
            capacity: self.capacity,
        }
    }

    fn push(&mut self, event: ObsEvent) {
        if self.ring.len() >= self.capacity {
            self.ring.pop_front();
            self.dropped += 1;
        }
        self.ring.push_back(event);
    }

    fn next_after(&self, cursor: u64) -> Option<&ObsEvent> {
        // The ring is ordered by seq, so the first match is the next event.
        self.ring.iter().find(|event| event.seq > cursor)
    }
}

/// A synchronous tap on the event stream. It runs under the bus lock for one
/// O(1) call; it must not emit or block. Host installs one only when the
/// bounded, pre-redacted provenance index is explicitly enabled.
#[derive(Clone)]
pub struct EventObserver(Arc<dyn Fn(&ObsEvent) + Send + Sync>);

impl fmt::Debug for EventObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EventObserver")
    }
}

impl EventObserver {
    pub fn new(f: impl Fn(&ObsEvent) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

#[derive(Debug)]
struct Inner {
    state: Mutex<State>,
    wake: Condvar,
    /// Taps copied for each emit. Observers are not subscribers: they receive
    /// every accepted event synchronously and in assigned sequence order, and
    /// adding one is a host construction-time opt-in.
    observers: Mutex<Vec<EventObserver>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Cloneable handle to the shared ring. Cloning shares the ring and counters.
#[derive(Clone, Debug)]
pub struct EventBus {
    inner: Arc<Inner>,
}

impl EventBus {
    /// A bus retaining at most `capacity` events (clamped to at least one).
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    ring: VecDeque::with_capacity(capacity.min(1024)),
                    capacity: capacity.max(1),
                    latest: 0,
                    emitted: 0,
                    dropped: 0,
                }),
                wake: Condvar::new(),
                observers: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Append an event and return its sequence number.
    ///
    /// The only lock taken is the ring mutex, held for an O(1) push; no
    /// subscriber or sink is waited on.
    pub fn emit(
        &self,
        at_us: u64,
        kind: EventKind,
        trigger: Option<Handle>,
        round: Option<u64>,
        data: Value,
    ) -> u64 {
        let event = ObsEvent {
            seq: 0,
            at_us,
            kind,
            trigger,
            round,
            data,
        };
        self.emit_event(event)
    }

    /// Append a prepared event; its `seq` is assigned by the bus.
    pub fn emit_event(&self, mut event: ObsEvent) -> u64 {
        let observers = self
            .inner
            .observers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut state = self.inner.lock();
        let seq = state.latest.checked_add(1).expect("observability seq overflow");
        state.latest = seq;
        state.emitted += 1;
        event.seq = seq;
        let observed = (!observers.is_empty()).then(|| event.clone());
        state.push(event);
        // Synchronous, ordered taps. They run while the bus lock is held so a
        // second emitter cannot deliver records out of sequence order; the
        // documented contract is short and non-blocking, and the host only
        // installs the bounded audit index here.
        if let Some(observed) = &observed {
            for observer in &observers {
                (observer.0)(observed);
            }
        }
        drop(state);
        self.inner.wake.notify_all();
        seq
    }

    /// Install a synchronous event tap. The host does this before exposing
    /// the bus to any producer; it is not a subscription and cannot lag.
    pub fn add_observer(&self, observer: EventObserver) {
        self.inner
            .observers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(observer);
    }

    /// Retained events with `seq > since_seq`, in ascending order.
    pub fn snapshot(&self, since_seq: u64) -> Vec<ObsEvent> {
        self.snapshot_with_stats(since_seq).0
    }

    /// Capture the cursor and eviction count with the exact events delivered.
    /// An emitter may advance the ring as soon as the caller starts formatting.
    pub(super) fn snapshot_with_stats(&self, since_seq: u64) -> (Vec<ObsEvent>, BusStats) {
        let state = self.inner.lock();
        let events = state
            .ring
            .iter()
            .filter(|event| event.seq > since_seq)
            .cloned()
            .collect();
        (events, state.stats())
    }

    pub fn stats(&self) -> BusStats {
        self.inner.lock().stats()
    }

    /// Events evicted because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.inner.lock().dropped
    }

    /// Highest sequence number handed out so far.
    pub fn latest_seq(&self) -> u64 {
        self.inner.lock().latest
    }

    pub fn capacity(&self) -> usize {
        self.inner.lock().capacity
    }

    /// Subscribe from the oldest retained event.
    pub fn subscribe(&self) -> Subscription {
        self.subscribe_since(0)
    }

    /// Subscribe from `cursor`: the first delivered event has `seq > cursor`.
    pub fn subscribe_since(&self, cursor: u64) -> Subscription {
        Subscription {
            bus: self.clone(),
            cursor,
            lagged: 0,
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

/// A cursor over the shared ring. Deliveries are strictly ordered by `seq`.
#[derive(Debug)]
pub struct Subscription {
    bus: EventBus,
    cursor: u64,
    lagged: u64,
}

impl Subscription {
    /// Sequence number of the last delivered event.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Events the ring evicted before this subscriber could read them.
    pub fn lagged(&self) -> u64 {
        self.lagged
    }

    /// Every retained event after the cursor, in ascending `seq` order.
    pub fn poll(&mut self) -> Vec<ObsEvent> {
        let inner = self.bus.inner.clone();
        let state = inner.lock();
        let mut out = Vec::new();
        while let Some(event) = self.take(&state) {
            out.push(event);
        }
        out
    }

    /// The next event, without waiting.
    pub fn next(&mut self) -> Option<ObsEvent> {
        let inner = self.bus.inner.clone();
        let state = inner.lock();
        self.take(&state)
    }

    /// The next event, waiting at most `timeout`. Returns `None` on timeout.
    pub fn next_timeout(&mut self, timeout: Duration) -> Option<ObsEvent> {
        let inner = self.bus.inner.clone();
        let deadline = Instant::now() + timeout;
        let mut state = inner.lock();
        loop {
            if let Some(event) = self.take(&state) {
                return Some(event);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = inner
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    fn take(&mut self, state: &State) -> Option<ObsEvent> {
        let event = state.next_after(self.cursor)?.clone();
        // A jump in seq means the ring evicted the events in between.
        self.lagged += event.seq.saturating_sub(self.cursor.saturating_add(1));
        self.cursor = event.seq;
        Some(event)
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn panel_cursor_cannot_skip_an_event_published_during_serialization() {
        let bus = EventBus::new(2);
        let publish = |n| bus.emit(n, EventKind::RoundStarted, None, Some(n), Value::Null);
        publish(1);
        publish(2);
        let (first, before) = bus.snapshot_with_stats(0);
        publish(3); // Arrives between snapshot and serialization. Evicts #1.
        assert_eq!(first.last().unwrap().seq, before.latest_seq);
        assert_eq!((before.latest_seq, before.dropped), (2, 0));
        let (next, after) = bus.snapshot_with_stats(before.latest_seq);
        assert_eq!(next.iter().map(|e| e.seq).collect::<Vec<_>>(), [3]);
        assert_eq!((after.latest_seq, after.dropped), (3, 1));
        let (empty, unchanged) = bus.snapshot_with_stats(99);
        assert!(empty.is_empty());
        assert_eq!(unchanged, after);
    }
}
