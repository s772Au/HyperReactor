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
use std::collections::{HashMap, VecDeque};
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
    // One marker per round with at least one effect still inside the ring.
    last_effect: HashMap<u64, u64>,
    capacity: usize,
    latest: u64,
    emitted: u64,
    dropped: u64,
}

fn effect_round(event: &ObsEvent) -> Option<u64> {
    let round = event.round?;
    match event.kind.as_str() {
        "effect.dispatched" | "effect.applied" | "effect.rejected" | "effect.uncertain" => {
            Some(round)
        }
        _ => None,
    }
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
            if let Some(old) = self.ring.pop_front()
                && let Some(round) = effect_round(&old)
                && self.last_effect.get(&round) == Some(&old.seq)
            {
                self.last_effect.remove(&round);
            }
            self.dropped += 1;
        }
        if let Some(round) = effect_round(&event) {
            self.last_effect.insert(round, event.seq);
        }
        self.ring.push_back(event);
    }

    /// Index of the first retained event with `seq > cursor`, or `len` when
    /// there is none. Every emit assigns `latest + 1`; a full ring evicts only
    /// its front before pushing that next sequence at the back. Retained
    /// sequence numbers are therefore contiguous and ascending, so the index
    /// is arithmetic rather than a scan of the ring.
    fn index_after(&self, cursor: u64) -> usize {
        let Some(front) = self.ring.front() else { return 0; };
        if cursor < front.seq {
            return 0;
        }
        // cursor >= front.seq: skip the front and every retained event up to
        // and including the cursor. `checked_add`/`try_from` keep an extreme
        // cursor (including u64::MAX on 32-bit targets) from wrapping into a
        // valid-looking index.
        let Some(index) = cursor
            .checked_sub(front.seq)
            .and_then(|delta| delta.checked_add(1))
            .and_then(|skip| usize::try_from(skip).ok())
        else {
            return self.ring.len();
        };
        index.min(self.ring.len())
    }

    fn next_after(&self, cursor: u64) -> Option<&ObsEvent> {
        let index = self.index_after(cursor);
        self.ring.get(index)
    }
}

/// A synchronous, ordered tap on the event stream. It runs after the event has
/// been committed to the ring and outside the ring lock. The callback must not
/// emit recursively or block. Host installs one only when the bounded,
/// pre-redacted provenance index or durable journal is explicitly enabled.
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
    /// Serializes observer delivery without extending the ring lock across a
    /// callback. This preserves sequence order while keeping observer work out
    /// of the event ring's critical section.
    observer_dispatch: Mutex<()>,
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
                    last_effect: HashMap::new(),
                    capacity: capacity.max(1),
                    latest: 0,
                    emitted: 0,
                    dropped: 0,
                }),
                wake: Condvar::new(),
                observers: Mutex::new(Vec::new()),
                observer_dispatch: Mutex::new(()),
            }),
        }
    }

    /// Append an event and return its sequence number.
    ///
    /// The ring lock covers only sequence assignment and the bounded push.
    /// Ordered observers run after that lock is released.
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
        // Keep callbacks in assigned sequence order, but never hold the ring
        // mutex while an observer performs its own work (for example queueing a
        // durable audit record).
        let _dispatch = self
            .inner
            .observer_dispatch
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut state = self.inner.lock();
        let seq = state.latest.checked_add(1).expect("observability seq overflow");
        state.latest = seq;
        state.emitted += 1;
        event.seq = seq;
        let observed = (!observers.is_empty()).then(|| event.clone());
        state.push(event);
        // Synchronous, ordered taps. The dispatch mutex above prevents a
        // second emitter from delivering records out of sequence order, while
        // the ring mutex is released before callbacks run.
        if let Some(observed) = &observed {
            drop(state);
            for observer in &observers {
                (observer.0)(observed);
            }
            self.inner.wake.notify_all();
            return seq;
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

    /// Advance a round's cursor across unrelated observations without copying
    /// their payloads. A newer empty selection still tells the caller to
    /// consult its bridge ledger in case another event evicted the effect.
    pub(crate) fn round_effects_since(
        &self,
        round: u64,
        cursor: u64,
    ) -> Option<(u64, Vec<ObsEvent>)> {
        let state = self.inner.lock();
        if cursor >= state.latest {
            return None;
        }
        let effects = match state.last_effect.get(&round) {
            Some(&last) if last > cursor => {
                let range = state.index_after(cursor)..state.index_after(last);
                state
                    .ring
                    .range(range)
                    .filter(|event| effect_round(event) == Some(round))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        };
        Some((state.latest, effects))
    }

    /// Capture the cursor and eviction count with the exact events delivered.
    /// An emitter may advance the ring as soon as the caller starts formatting.
    pub(super) fn snapshot_with_stats(&self, since_seq: u64) -> (Vec<ObsEvent>, BusStats) {
        let state = self.inner.lock();
        // Locate the suffix by contiguous-seq arithmetic under the same lock,
        // then clone only those new events. Cursor stats still describe this
        // exact snapshot even if an emitter advances the ring afterwards.
        let start = state.index_after(since_seq);
        let events = state.ring.range(start..).cloned().collect();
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
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn round_effects_match_snapshot_filtering_including_lag_eviction_and_future_cursors() {
        for capacity in [1, 3, 17] {
            let bus = EventBus::new(capacity);
            for n in 1..=80 {
                let kind = match n % 7 {
                    0 => EventKind::EffectDispatched,
                    1 => EventKind::EffectRejected,
                    2 => EventKind::EffectUncertain,
                    3 => EventKind::EffectApplied,
                    4 => EventKind::Other("effect.applied".into()),
                    _ => EventKind::FrameCaptured,
                };
                bus.emit(n, kind, None, (n % 5 != 0).then_some(n % 4), Value::from(n));
                for cursor in [0, n / 2, n - 1, n, u64::MAX] {
                    let all = bus.snapshot(cursor);
                    for round in 0..5 {
                        let expected = all.last().map(|last| {
                            (
                                last.seq,
                                all.iter()
                                    .filter(|event| {
                                        event.round == Some(round)
                                            && matches!(
                                                event.kind.as_str(),
                                                "effect.dispatched"
                                                    | "effect.applied"
                                                    | "effect.rejected"
                                                    | "effect.uncertain"
                                            )
                                    })
                                    .cloned()
                                    .collect(),
                            )
                        });
                        assert_eq!(bus.round_effects_since(round, cursor), expected);
                    }
                }
                assert!(bus.inner.lock().last_effect.len() <= capacity);
            }
            for n in 0..capacity as u64 {
                bus.emit(n, EventKind::FrameCaptured, None, Some(n), Value::Null);
            }
            assert!(bus.inner.lock().last_effect.is_empty());
        }
    }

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

    #[test]
    fn observer_can_read_the_bus_without_reentering_the_ring_lock() {
        let bus = EventBus::new(4);
        let callback_bus = bus.clone();
        let called = Arc::new(AtomicBool::new(false));
        let callback_called = Arc::clone(&called);
        bus.add_observer(EventObserver::new(move |event| {
            assert_eq!(
                callback_bus.snapshot(0).last().map(|item| item.seq),
                Some(event.seq)
            );
            callback_called.store(true, Ordering::Release);
        }));
        assert_eq!(
            bus.emit(1, EventKind::RoundStarted, None, None, Value::Null),
            1
        );
        assert!(called.load(Ordering::Acquire));
    }

    fn publish(bus: &EventBus, last: u64) {
        for n in 1..=last {
            assert_eq!(bus.emit(n, EventKind::RoundStarted, None, Some(n), Value::Null), n);
        }
    }

    fn seqs(events: &[ObsEvent]) -> Vec<u64> {
        events.iter().map(|event| event.seq).collect()
    }

    fn assert_snapshot(bus: &EventBus, cursor: u64, expected: &[u64]) {
        let (events, stats) = bus.snapshot_with_stats(cursor);
        assert_eq!(seqs(&events), expected, "snapshot_with_stats({cursor})");
        assert_eq!(stats, bus.stats(), "snapshot_with_stats({cursor}) stats");
        assert_eq!(seqs(&bus.snapshot(cursor)), expected, "snapshot({cursor})");
        assert!(expected.len() <= stats.retained, "returned suffix fits inside retained count");
    }

    #[test]
    fn snapshot_suffix_matches_every_cursor_position_and_extremes() {
        let bus = EventBus::new(8);
        for cursor in [0, 1, 99, u64::MAX - 1, u64::MAX] {
            assert_snapshot(&bus, cursor, &[]);
            let (events, stats) = bus.snapshot_with_stats(cursor);
            assert!(events.is_empty());
            assert_eq!((stats.latest_seq, stats.emitted, stats.dropped, stats.retained, stats.capacity), (0, 0, 0, 0, 8));
        }
        publish(&bus, 5);
        for cursor in 0u64..=7 {
            let expected: Vec<u64> = if cursor < 5 { (cursor + 1..=5).collect() } else { Vec::new() };
            assert_snapshot(&bus, cursor, &expected);
        }
        for cursor in [6, 7, 50, u64::MAX - 1, u64::MAX] {
            assert_snapshot(&bus, cursor, &[]);
        }
        let (_, stats) = bus.snapshot_with_stats(3);
        assert_eq!((stats.latest_seq, stats.emitted, stats.dropped, stats.retained, stats.capacity), (5, 5, 0, 5, 8));
    }

    #[test]
    fn snapshot_with_evicted_ring_returns_only_the_retained_new_suffix() {
        let bus = EventBus::new(4);
        publish(&bus, 6);
        let retained_stats = bus.stats();
        assert_eq!((retained_stats.latest_seq, retained_stats.emitted, retained_stats.dropped, retained_stats.retained, retained_stats.capacity), (6, 6, 2, 4, 4));
        let cases: Vec<(u64, Vec<u64>)> = vec![
            (0, vec![3, 4, 5, 6]),
            (1, vec![3, 4, 5, 6]),
            (2, vec![3, 4, 5, 6]),
            (3, vec![4, 5, 6]),
            (4, vec![5, 6]),
            (5, vec![6]),
            (6, vec![]),
            (7, vec![]),
            (99, vec![]),
            (u64::MAX, vec![]),
        ];
        for (cursor, expected) in cases {
            assert_snapshot(&bus, cursor, &expected);
            let (events, stats) = bus.snapshot_with_stats(cursor);
            assert_eq!(stats, retained_stats, "stats must describe the exact snapshot at cursor {cursor}");
            assert!(events.iter().all(|event| event.seq > cursor), "every returned event is newer than the cursor");
            assert_eq!(seqs(&events), expected);
        }
    }

    #[test]
    fn capacity_one_ring_keeps_exact_snapshot_and_subscription_semantics() {
        let bus = EventBus::new(1);
        assert_snapshot(&bus, 0, &[]);
        assert_snapshot(&bus, 1, &[]);
        assert_snapshot(&bus, u64::MAX, &[]);
        publish(&bus, 1);
        assert_eq!((bus.stats().latest_seq, bus.stats().dropped, bus.stats().retained), (1, 0, 1));
        for (cursor, expected) in [(0u64, vec![1u64]), (1, vec![]), (2, vec![]), (u64::MAX, vec![])] {
            assert_snapshot(&bus, cursor, &expected);
        }
        assert_eq!(bus.emit(2, EventKind::RoundStarted, None, Some(2), Value::Null), 2, "the next emit continues seq after the capacity-one eviction");
        let stats = bus.stats();
        assert_eq!((stats.latest_seq, stats.emitted, stats.dropped, stats.retained, stats.capacity), (2, 2, 1, 1, 1));
        for (cursor, expected) in [(0u64, vec![2u64]), (1, vec![2]), (2, vec![]), (u64::MAX, vec![])] {
            assert_snapshot(&bus, cursor, &expected);
        }
        let mut old = bus.subscribe_since(0);
        let event = old.next().expect("retained capacity-one event");
        assert_eq!(event.seq, 2);
        assert_eq!((old.cursor(), old.lagged()), (2, 1), "cursor0 missed the evicted seq1");
        assert!(old.next().is_none());
        assert!(old.poll().is_empty());
        let mut exact = bus.subscribe_since(1);
        assert_eq!(exact.next().expect("seq2 is newer than cursor1").seq, 2);
        assert_eq!((exact.cursor(), exact.lagged()), (2, 0));
        assert!(exact.next().is_none());
    }

    #[test]
    fn subscription_next_after_positions_lag_and_consumes_each_retained_event_once() {
        let bus = EventBus::new(3);
        publish(&bus, 5); // retained [3,4,5], dropped 2
        let mut old = bus.subscribe_since(0);
        assert_eq!(old.next().expect("oldest retained").seq, 3);
        assert_eq!((old.cursor(), old.lagged()), (3, 2));
        assert_eq!(old.next().expect("next retained").seq, 4);
        assert_eq!((old.cursor(), old.lagged()), (4, 2));
        assert_eq!(seqs(&old.poll()), [5], "poll drains exactly the remaining suffix");
        assert_eq!((old.cursor(), old.lagged()), (5, 2));
        assert!(old.next().is_none());
        assert!(old.poll().is_empty());

        let mut front = bus.subscribe_since(3);
        assert_eq!(seqs(&front.poll()), [4, 5], "cursor equal to oldest skips that oldest");
        assert_eq!((front.cursor(), front.lagged()), (5, 0));

        let mut near = bus.subscribe_since(4);
        assert_eq!(near.next().expect("one event after near-tail cursor").seq, 5);
        assert_eq!((near.cursor(), near.lagged()), (5, 0));
        assert!(near.next().is_none());

        let mut latest = bus.subscribe_since(5);
        assert!(latest.next().is_none());
        assert!(latest.poll().is_empty());
        assert_eq!((latest.cursor(), latest.lagged()), (5, 0));

        let mut above = bus.subscribe_since(99);
        assert!(above.next().is_none());
        assert!(above.poll().is_empty());
        assert_eq!((above.cursor(), above.lagged()), (99, 0));

        let mut live = bus.subscribe_since(5);
        assert!(live.next().is_none());
        assert_eq!(bus.emit(6, EventKind::RoundFinished, None, Some(6), Value::Null), 6);
        assert_eq!(live.next().expect("future emit after existing cursor").seq, 6);
        assert_eq!((live.cursor(), live.lagged()), (6, 0));
        assert!(live.next().is_none());
        assert_snapshot(&bus, 5, &[6]);
    }

}

