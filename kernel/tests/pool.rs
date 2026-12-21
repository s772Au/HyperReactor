//! Semantics of the resident worker pool: what a lane accepts, in which order
//! it runs, what a cancel does, and what a shutdown reclaims.
//!
//! Every expectation below is analytic — a start order, a cancel result, a
//! thread-creation count, a refusal reason. The only timing bounds are hang
//! bounds: the machine runs other builds, so "late" means a deadlock or a lost
//! wake-up, never a millisecond. The one latency comparison (cold against
//! warm start) is deliberately loose: it compares the worst of several cold
//! samples with the median of many warm ones.
//!
//! The last four tests are the caller-side patterns `docs/POOL.md` documents.
//! The pool itself knows nothing about ordered, latest, parallel or exclusive
//! lanes; these tests show what a caller has to do to keep those semantics.
use hyperreactor_kernel::pool::{
    CancelOutcome, CancelToken, Lane, Outcome, Pool, PoolConfig, PoolError, ShutdownReport, State,
    SubmitError, Ticket, TicketError,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How long a test waits for something that has to happen.
const LONG: Duration = Duration::from_secs(20);

/// How many fresh pools the cold start is sampled from.
const COLD_POOLS: usize = 12;
/// How many warm submits are measured, after [`WARMUP`].
const WARM_SAMPLES: usize = 200;
/// Submits that are thrown away before the warm measurement.
const WARMUP: usize = 64;

fn config(short_workers: usize, short_queue: usize, long_workers: usize) -> PoolConfig {
    PoolConfig {
        short_workers,
        short_queue,
        long_workers,
        shutdown_grace: Duration::from_millis(500),
    }
}

/// A latch that lets a test hold a task inside its body.
#[derive(Clone, Default)]
struct Gate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

#[derive(Default)]
struct GateState {
    open: bool,
    arrived: usize,
}

impl Gate {
    fn new() -> Self {
        Self::default()
    }

    /// Announce that a task reached its body. Never blocks.
    fn arrive(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.arrived += 1;
        cv.notify_all();
    }

    /// Announce that a task reached its body, then block until [`Gate::open`].
    fn hold(&self) {
        self.arrive();
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.open {
            state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Block until `n` tasks have announced themselves.
    fn wait_for(&self, n: usize) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + LONG;
        while state.arrived < n {
            let now = Instant::now();
            assert!(
                now < deadline,
                "only {} of {n} tasks reached their body",
                state.arrived
            );
            state = cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn open(&self) {
        let (lock, cv) = &*self.inner;
        lock.lock().unwrap_or_else(PoisonError::into_inner).open = true;
        cv.notify_all();
    }
}

/// Wait for a ticket and insist that it ended.
fn done(pool: &Pool, ticket: Ticket) -> Outcome {
    let outcome = pool
        .wait(ticket, LONG)
        .expect("the ticket belongs to this pool")
        .expect("the pool lost a ticket it issued");
    assert!(
        !matches!(outcome.state(), State::Queued | State::Running),
        "the task is still {outcome:?} after {LONG:?}"
    );
    outcome
}

/// Poll a ticket of this pool; a ticket of another pool is a test failure.
fn poll(pool: &Pool, ticket: Ticket) -> Option<Outcome> {
    pool.poll(ticket)
        .expect("the ticket belongs to this pool")
}

/// Cancel a ticket of this pool; a ticket of another pool is a test failure.
fn cancel(pool: &Pool, ticket: Ticket) -> CancelOutcome {
    pool.cancel(ticket)
        .expect("the ticket belongs to this pool")
}

/// One submit-to-start sample: the time from just before `submit_short` to
/// the first instruction of the task body.
fn start_sample(pool: &Pool) -> u64 {
    let (tx, rx) = mpsc::channel();
    let submitted = Instant::now();
    let ticket = pool
        .submit_short(move |_| tx.send(Instant::now()).expect("the sample was dropped"), CancelToken::new())
        .expect("the warm pool refused a short task");
    let started = rx
        .recv_timeout(LONG)
        .expect("the task never reached its body");
    assert_eq!(done(pool, ticket).state(), State::Finished);
    started.saturating_duration_since(submitted).as_nanos() as u64
}

/// Nearest-rank percentile of a sorted sample.
fn percentile(sorted: &[u64], p: f64) -> u64 {
    assert!(!sorted.is_empty(), "no samples");
    let last = sorted.len() - 1;
    let index = ((last as f64) * p).round() as usize;
    sorted[index.min(last)]
}

#[test]
fn the_pool_is_shareable() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Pool>();
    assert_send_sync::<CancelToken>();
}

#[test]
fn a_pool_needs_a_short_worker() {
    assert!(matches!(
        Pool::new(config(0, 4, 1)),
        Err(PoolError::NoShortWorkers)
    ));
}

#[test]
fn a_cold_pool_starts_its_first_task_later_than_a_warm_one() {
    // Cold: the first submit after `Pool::new` returns, when the short
    // workers may still be starting up.
    let mut cold = Vec::with_capacity(COLD_POOLS);
    let mut pool = None;
    for _ in 0..COLD_POOLS {
        let fresh = Pool::new(config(2, 8, 1)).expect("pool");
        assert_eq!(fresh.metrics().short_threads_created, 2);
        assert_eq!(fresh.metrics().long_threads_created, 0);
        cold.push(start_sample(&fresh));
        pool = Some(fresh);
    }
    let pool = pool.expect("a pool");

    for _ in 0..WARMUP {
        start_sample(&pool);
    }
    let warm: Vec<u64> = (0..WARM_SAMPLES).map(|_| start_sample(&pool)).collect();

    cold.sort_unstable();
    let mut warm = warm;
    warm.sort_unstable();
    let cold_max = percentile(&cold, 1.0);
    let warm_p50 = percentile(&warm, 0.50);
    eprintln!(
        "cold start ns: p50 {} max {cold_max}; warm start ns: p50 {warm_p50} p99 {}",
        percentile(&cold, 0.50),
        percentile(&warm, 0.99)
    );
    assert_eq!(cold.len(), COLD_POOLS);
    assert_eq!(warm.len(), WARM_SAMPLES);
    // The worst cold start includes a thread that is still coming up; the
    // median warm start only wakes a parked worker.
    assert!(
        warm_p50 <= cold_max,
        "warm p50 {warm_p50} ns is above the worst cold start {cold_max} ns"
    );
    // Neither phase created a thread beyond the two short workers.
    assert_eq!(pool.metrics().threads_created, 2);
    pool.shutdown();
}

#[test]
fn one_instance_runs_what_it_accepted_in_submission_order() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let starts = Arc::new(Mutex::new(Vec::new()));

    let held = pool
        .submit_short(
            {
                let gate = gate.clone();
                let starts = Arc::clone(&starts);
                move |_| {
                    gate.hold();
                    starts.lock().unwrap_or_else(PoisonError::into_inner).push(0u32);
                }
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);

    // The only short worker is busy: these four wait behind it.
    let mut queued = Vec::new();
    for id in 1..5u32 {
        let starts = Arc::clone(&starts);
        queued.push(
            pool.submit_short(
                move |_| starts.lock().unwrap_or_else(PoisonError::into_inner).push(id),
                CancelToken::new(),
            )
            .expect("submit"),
        );
    }
    let metrics = pool.metrics();
    assert_eq!(metrics.short_queued, 4);
    assert_eq!(metrics.queued, 4);
    assert_eq!(metrics.queue_high_water, 4);
    assert_eq!(metrics.short_idle, 0);
    assert_eq!(
        queued
            .iter()
            .map(|ticket| poll(&pool, *ticket).map(|outcome| outcome.state()))
            .collect::<Vec<_>>(),
        vec![Some(State::Queued); 4]
    );

    gate.open();
    assert_eq!(done(&pool, held).state(), State::Finished);
    for ticket in queued {
        assert_eq!(done(&pool, ticket).state(), State::Finished);
    }
    assert_eq!(
        *starts.lock().unwrap_or_else(PoisonError::into_inner),
        vec![0, 1, 2, 3, 4]
    );
    let metrics = pool.metrics();
    assert_eq!(metrics.started, 5);
    assert_eq!(metrics.finished, 5);
    assert!(metrics.queue_wait_max_ns > 0, "a queued task waited no time");
    pool.shutdown();
}

#[test]
fn a_full_lane_refuses_with_its_reason() {
    let pool = Pool::new(config(2, 2, 1)).expect("pool");
    let gate = Gate::new();

    // Both short workers and the only long thread are held.
    let mut held = Vec::new();
    for _ in 0..2 {
        let gate = gate.clone();
        held.push(
            pool.submit_short(move |_| gate.hold(), CancelToken::new())
                .expect("submit"),
        );
    }
    let long = pool
        .spawn_long(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("spawn");
    gate.wait_for(3);

    // Two more short tasks fit in the bounded queue.
    let mut queued = Vec::new();
    for id in 0..2u32 {
        queued.push(
            pool.submit_short(move |_| id, CancelToken::new())
                .expect("submit"),
        );
    }
    // The next one does not, and says why.
    assert_eq!(
        pool.submit_short(|_| 0u32, CancelToken::new())
            .expect_err("the short queue is full"),
        SubmitError::PoolFull {
            lane: Lane::Short,
            workers: 2,
            queued: 2
        }
    );
    // The long lane refuses at once: its only thread is busy and the cap is
    // reached, so nothing waits behind it.
    assert_eq!(
        pool.spawn_long(|_| (), CancelToken::new())
            .expect_err("the long lane is full"),
        SubmitError::PoolFull {
            lane: Lane::Long,
            workers: 1,
            queued: 0
        }
    );
    let metrics = pool.metrics();
    assert_eq!(metrics.short_queued, 2);
    assert_eq!(metrics.long_queued, 0);
    assert_eq!(metrics.short_idle, 0);
    assert_eq!(metrics.long_idle, 0);
    assert_eq!(metrics.rejected_full, 2);
    assert_eq!(metrics.rejected(), 2);

    gate.open();
    for ticket in held.drain(..).chain(queued) {
        assert_eq!(done(&pool, ticket).state(), State::Finished);
    }
    assert_eq!(done(&pool, long).state(), State::Finished);
    // The refused tasks never ran: only the accepted ones did.
    let metrics = pool.metrics();
    assert_eq!(metrics.submitted, 5);
    assert_eq!(metrics.finished, 5);
    assert_eq!(metrics.rejected_full, 2);
    pool.shutdown();
}

#[test]
fn a_long_task_holding_its_thread_does_not_starve_short_callbacks() {
    let pool = Pool::new(config(2, 64, 1)).expect("pool");
    let gate = Gate::new();
    let finished = Arc::new(AtomicUsize::new(0));

    let long = pool
        .spawn_long(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("spawn");
    gate.wait_for(1);
    assert_eq!(pool.metrics().long_idle, 0);

    // Every short callback finishes while the long task still holds its thread.
    let mut tickets = Vec::new();
    for _ in 0..50 {
        let finished = Arc::clone(&finished);
        tickets.push(
            pool.submit_short(
                move |_| {
                    finished.fetch_add(1, Ordering::SeqCst);
                },
                CancelToken::new(),
            )
            .expect("submit"),
        );
    }
    for ticket in tickets {
        assert_eq!(done(&pool, ticket).state(), State::Finished);
    }
    assert_eq!(finished.load(Ordering::SeqCst), 50);
    assert_eq!(poll(&pool, long).map(|outcome| outcome.state()), Some(State::Running));
    let metrics = pool.metrics();
    assert_eq!(metrics.long_idle, 0);
    assert_eq!(metrics.long_threads_created, 1);
    assert_eq!(metrics.short_threads_created, 2);

    gate.open();
    assert_eq!(done(&pool, long).state(), State::Finished);
    pool.shutdown();
}

#[test]
fn a_queued_task_that_is_cancelled_never_runs() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let ran = Arc::new(AtomicBool::new(false));

    let held = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);

    let queued = pool
        .submit_short(
            {
                let ran = Arc::clone(&ran);
                move |_| ran.store(true, Ordering::SeqCst)
            },
            CancelToken::new(),
        )
        .expect("submit");
    assert_eq!(poll(&pool, queued).map(|outcome| outcome.state()), Some(State::Queued));

    assert_eq!(cancel(&pool, queued), CancelOutcome::Queued);
    let metrics = pool.metrics();
    assert_eq!(metrics.cancelled_queued, 1);
    assert_eq!(metrics.queued, 0);

    gate.open();
    assert_eq!(done(&pool, held).state(), State::Finished);
    // The cancelled ticket reports what happened without running the task.
    assert_eq!(done(&pool, queued).state(), State::Cancelled);
    assert!(!ran.load(Ordering::SeqCst), "a cancelled task ran");
    // A retired ticket is unknown, and cancelling it again does nothing.
    assert!(poll(&pool, queued).is_none());
    assert_eq!(cancel(&pool, queued), CancelOutcome::Unknown);
    assert_eq!(pool.metrics().cancelled_queued, 1);
    pool.shutdown();
}

#[test]
fn a_running_task_leaves_when_its_token_is_set() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();

    let ticket = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |token| {
                    gate.arrive();
                    while !token.cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    "left"
                }
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);
    assert_eq!(poll(&pool, ticket).map(|outcome| outcome.state()), Some(State::Running));

    assert_eq!(cancel(&pool, ticket), CancelOutcome::Running);
    assert_eq!(pool.metrics().cancelled_running, 1);
    let outcome = done(&pool, ticket);
    assert_eq!(outcome.state(), State::Finished);
    assert!(matches!(outcome, Outcome::Finished { cancelled: true, .. }));
    assert_eq!(outcome.into_value::<&'static str>(), Some("left"));

    // The worker survived and takes the next task.
    let next = pool
        .submit_short(|_| 42u32, CancelToken::new())
        .expect("submit");
    assert_eq!(done(&pool, next).into_value::<u32>(), Some(42));
    // A ticket that ended cannot be cancelled any more.
    assert_eq!(cancel(&pool, next), CancelOutcome::Unknown);
    pool.shutdown();
}

#[test]
fn a_token_cancelled_by_the_caller_stops_what_it_was_submitted_with() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let round = CancelToken::new();

    let held = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);
    let queued = pool
        .submit_short(
            |_| -> u32 { unreachable!("a cancelled task must not run") },
            round.clone(),
        )
        .expect("submit");

    // The caller cancels the token it submitted with, not the ticket.
    round.cancel();
    assert_eq!(
        pool.submit_short(|_| (), round.clone())
            .expect_err("the token is already cancelled"),
        SubmitError::Cancelled
    );
    gate.open();
    assert_eq!(done(&pool, held).state(), State::Finished);
    // The worker skips it: a task whose token is set never starts.
    assert_eq!(done(&pool, queued).state(), State::Cancelled);
    assert_eq!(pool.metrics().cancelled_queued, 1);
    assert_eq!(pool.metrics().rejected_cancelled, 1);
    pool.shutdown();
}

#[test]
fn a_pool_without_an_idle_thread_still_cancels_and_reclaims() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();

    let leave = |gate: Gate| {
        move |token: CancelToken| {
            gate.arrive();
            while !token.cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            true
        }
    };
    let short = pool
        .submit_short(leave(gate.clone()), CancelToken::new())
        .expect("submit");
    let long = pool
        .spawn_long(leave(gate.clone()), CancelToken::new())
        .expect("spawn");
    gate.wait_for(2);
    let queued = pool
        .submit_short(
            |_| -> u32 { unreachable!("a cancelled task must not run") },
            CancelToken::new(),
        )
        .expect("submit");

    // Every thread of the pool is busy and one task waits behind them.
    let metrics = pool.metrics();
    assert_eq!((metrics.short_idle, metrics.long_idle), (0, 0));
    assert_eq!(metrics.queued, 1);

    // Cancelling needs no worker: not for the queued task, not for the
    // running ones.
    assert_eq!(cancel(&pool, queued), CancelOutcome::Queued);
    assert_eq!(cancel(&pool, short), CancelOutcome::Running);
    assert_eq!(cancel(&pool, long), CancelOutcome::Running);
    assert_eq!(pool.metrics().queued, 0);

    assert_eq!(done(&pool, queued).state(), State::Cancelled);
    for ticket in [short, long] {
        let outcome = done(&pool, ticket);
        assert!(matches!(outcome, Outcome::Finished { cancelled: true, .. }));
        assert_eq!(outcome.into_value::<bool>(), Some(true));
    }

    // The stop reclaims every thread, though none of them was idle when it
    // started.
    let report = pool.shutdown();
    assert_eq!(
        report,
        ShutdownReport {
            queued_cancelled: 0,
            threads_joined: 2,
            threads_left: 0
        }
    );
    let metrics = pool.metrics();
    assert_eq!(metrics.threads_exited, metrics.threads_created);
    assert_eq!(metrics.threads_created, 2);
}

#[test]
fn cancel_all_stops_everything_and_keeps_the_pool_usable() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let leave = |gate: Gate| {
        move |token: CancelToken| {
            gate.arrive();
            while !token.cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
        }
    };
    let short = pool
        .submit_short(leave(gate.clone()), CancelToken::new())
        .expect("submit");
    let long = pool
        .spawn_long(leave(gate.clone()), CancelToken::new())
        .expect("spawn");
    gate.wait_for(2);
    let first = pool
        .submit_short(
            |_| -> u32 { unreachable!("a cancelled task must not run") },
            CancelToken::new(),
        )
        .expect("submit");
    let second = pool
        .submit_short(
            |_| -> u32 { unreachable!("a cancelled task must not run") },
            CancelToken::new(),
        )
        .expect("submit");

    // Two queued and two running.
    assert_eq!(pool.cancel_all(), 4);
    assert_eq!(pool.metrics().queued, 0);
    assert_eq!(done(&pool, first).state(), State::Cancelled);
    assert_eq!(done(&pool, second).state(), State::Cancelled);
    assert_eq!(done(&pool, short).state(), State::Finished);
    assert_eq!(done(&pool, long).state(), State::Finished);

    // The pool still works.
    let next = pool
        .submit_short(|_| 1u8, CancelToken::new())
        .expect("submit");
    assert_eq!(done(&pool, next).into_value::<u8>(), Some(1));
    pool.shutdown();
}

#[test]
fn a_warm_pool_never_creates_a_thread_again() {
    let pool = Pool::new(config(2, 8, 2)).expect("pool");
    assert_eq!(pool.metrics().threads_created, 2, "the short workers start at once");

    // Grow the long lane to its cap.
    let gate = Gate::new();
    let mut held = Vec::new();
    for _ in 0..2 {
        let gate = gate.clone();
        held.push(
            pool.spawn_long(move |_| gate.hold(), CancelToken::new())
                .expect("spawn"),
        );
    }
    gate.wait_for(2);
    assert_eq!(pool.metrics().threads_created, 4);
    assert_eq!(
        pool.spawn_long(|_| (), CancelToken::new())
            .expect_err("the long lane is at its cap"),
        SubmitError::PoolFull {
            lane: Lane::Long,
            workers: 2,
            queued: 0
        }
    );
    gate.open();
    for ticket in held {
        assert_eq!(done(&pool, ticket).state(), State::Finished);
    }

    // Warm: more work than the pool has threads, on both lanes.
    let warm = pool.metrics();
    assert_eq!(warm.short_threads_created, 2);
    assert_eq!(warm.long_threads_created, 2);
    for round in 0..200u32 {
        let short = pool
            .submit_short(move |_| round, CancelToken::new())
            .expect("submit");
        assert_eq!(done(&pool, short).into_value::<u32>(), Some(round));
        if round % 10 == 0 {
            let long = pool.spawn_long(move |_| round, CancelToken::new()).expect("spawn");
            assert_eq!(done(&pool, long).into_value::<u32>(), Some(round));
        }
    }
    let after = pool.metrics();
    assert_eq!(after.threads_created, warm.threads_created);
    assert_eq!(after.threads_created, 4);
    assert_eq!(after.long_threads_created, 2);
    // Two held long tasks, then 200 short and 20 long ones.
    assert_eq!(after.submitted, 222);
    assert_eq!(after.started, 222);
    assert_eq!(after.finished, 222);
    pool.shutdown();
}

#[test]
fn shutdown_refuses_new_work_and_reclaims_the_threads() {
    let pool = Pool::new(config(2, 8, 1)).expect("pool");
    let short = pool
        .submit_short(|_| 7u32, CancelToken::new())
        .expect("submit");
    let long = pool.spawn_long(|_| (), CancelToken::new()).expect("spawn");
    assert_eq!(done(&pool, short).into_value::<u32>(), Some(7));
    assert_eq!(done(&pool, long).state(), State::Finished);

    let created = pool.metrics().threads_created;
    assert_eq!(created, 3);
    let report = pool.shutdown();
    assert_eq!(
        report,
        ShutdownReport {
            queued_cancelled: 0,
            threads_joined: 3,
            threads_left: 0
        }
    );
    assert!(pool.is_shut_down());
    assert_eq!(
        pool.submit_short(|_| (), CancelToken::new())
            .expect_err("a shut pool takes nothing"),
        SubmitError::ShutDown
    );
    assert_eq!(
        pool.spawn_long(|_| (), CancelToken::new())
            .expect_err("a shut pool takes nothing"),
        SubmitError::ShutDown
    );
    let metrics = pool.metrics();
    assert_eq!(metrics.rejected_shutdown, 2);
    assert_eq!(metrics.threads_exited, created);
    // A second shutdown has nothing left to reclaim.
    assert_eq!(pool.shutdown().threads_left, 0);
}

#[test]
fn shutdown_waits_a_bounded_time_for_a_task_that_ignores_its_token() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let ticket = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);

    let started = Instant::now();
    let report = pool.shutdown_with(Duration::from_millis(50));
    let waited = started.elapsed();
    assert!(waited < LONG, "the shutdown waited {waited:?}");
    assert_eq!(
        report,
        ShutdownReport {
            queued_cancelled: 0,
            threads_joined: 0,
            threads_left: 1
        }
    );
    // The token was set, and the ticket is still visible.
    assert_eq!(poll(&pool, ticket).map(|outcome| outcome.state()), Some(State::Running));

    // The detached thread ends as soon as its task returns.
    gate.open();
    let deadline = Instant::now() + LONG;
    while pool.metrics().threads_exited < pool.metrics().threads_created {
        assert!(Instant::now() < deadline, "the detached worker never ended");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_panicking_task_is_reported_and_its_worker_survives() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let ticket = pool
        .submit_short(|_| panic!("the task gave up"), CancelToken::new())
        .expect("submit");
    let outcome = done(&pool, ticket);
    assert_eq!(outcome.state(), State::Panicked);
    assert!(matches!(&outcome, Outcome::Panicked(message) if message.contains("gave up")));
    assert_eq!(pool.metrics().panicked, 1);

    let next = pool
        .submit_short(|_| 1u8, CancelToken::new())
        .expect("submit");
    assert_eq!(done(&pool, next).into_value::<u8>(), Some(1));
    pool.shutdown();
}

#[test]
fn a_terminal_outcome_is_handed_out_once_whatever_it_is() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();

    // One task that returns, one that panics, one that is cancelled while it
    // waits: all three are terminal, and all three are handed out once.
    let finished = pool
        .submit_short(|_| 1u8, CancelToken::new())
        .expect("submit");
    let panicked = pool
        .submit_short(|_| panic!("gave up"), CancelToken::new())
        .expect("submit");
    let held = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);
    let cancelled = pool
        .submit_short(
            |_| -> u8 { unreachable!("a cancelled task must not run") },
            CancelToken::new(),
        )
        .expect("submit");
    assert_eq!(cancel(&pool, cancelled), CancelOutcome::Queued);
    gate.open();
    assert_eq!(done(&pool, held).state(), State::Finished);

    for (ticket, state) in [
        (finished, State::Finished),
        (panicked, State::Panicked),
        (cancelled, State::Cancelled),
    ] {
        assert_eq!(done(&pool, ticket).state(), state);
        // The ticket is retired: a second poll has nothing to hand out, and a
        // cancel no longer finds it.
        assert!(poll(&pool, ticket).is_none());
        assert_eq!(cancel(&pool, ticket), CancelOutcome::Unknown);
    }
    pool.shutdown();
}

#[test]
fn cancelling_one_running_task_several_times_counts_it_once() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let ticket = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |token| {
                    gate.arrive();
                    while !token.cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);

    // The same running task, cancelled again and again.
    for _ in 0..3 {
        assert_eq!(cancel(&pool, ticket), CancelOutcome::Running);
    }
    assert_eq!(pool.metrics().cancelled_running, 1);
    // A bulk cancel does not count it a second time either.
    assert_eq!(pool.cancel_all(), 0);
    assert_eq!(pool.metrics().cancelled_running, 1);
    assert_eq!(pool.metrics().cancelled(), 1);
    assert_eq!(done(&pool, ticket).state(), State::Finished);
    pool.shutdown();
}

#[test]
fn a_ticket_of_another_pool_is_refused_and_changes_nothing() {
    let first = Pool::new(config(1, 8, 1)).expect("pool");
    let second = Pool::new(config(1, 8, 1)).expect("pool");
    assert_ne!(first.id(), second.id());
    // Every clone of a pool is the same pool.
    assert_eq!(first.clone().id(), first.id());

    let gate = Gate::new();
    let ticket = first
        .submit_short(
            {
                let gate = gate.clone();
                move |token| {
                    gate.arrive();
                    while !token.cancelled() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    "left"
                }
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);
    assert_eq!(ticket.pool_id(), first.id());

    // The second pool refuses every operation on it, and nothing it did
    // reaches the first pool.
    assert_eq!(second.poll(ticket).unwrap_err(), TicketError::Foreign);
    assert_eq!(second.cancel(ticket).unwrap_err(), TicketError::Foreign);
    assert_eq!(
        second.wait(ticket, Duration::from_millis(1)).unwrap_err(),
        TicketError::Foreign
    );
    assert_eq!(second.forget(ticket).unwrap_err(), TicketError::Foreign);
    assert_eq!(first.metrics().cancelled_running, 0);
    assert_eq!(first.metrics().cancelled(), 0);
    assert_eq!(
        poll(&first, ticket).map(|outcome| outcome.state()),
        Some(State::Running)
    );

    // The pool that issued it still owns it.
    assert_eq!(cancel(&first, ticket), CancelOutcome::Running);
    assert_eq!(done(&first, ticket).into_value::<&'static str>(), Some("left"));
    first.shutdown();
    second.shutdown();
}

/// One source of an ordered lane: it submits the next task only when the
/// previous one of the same source has ended.
#[derive(Default)]
struct Source {
    queue: VecDeque<u32>,
    running: Option<Ticket>,
}

/// What a caller-side lane submits: a short task that returns its own id.
type Task = Box<dyn FnOnce(CancelToken) -> u32 + Send>;

impl Source {
    fn pump(&mut self, pool: &Pool, task: impl Fn(u32) -> Task) {
        if self.running.is_none()
            && let Some(id) = self.queue.pop_front()
        {
            self.running = Some(
                pool.submit_short(task(id), CancelToken::new())
                    .expect("submit"),
            );
        }
    }

    /// Poll the running task; returns `true` when the source is drained.
    fn poll(&mut self, pool: &Pool, task: impl Fn(u32) -> Task) -> bool {
        if let Some(ticket) = self.running {
            match poll(pool, ticket).map(|outcome| outcome.state()) {
                Some(State::Queued | State::Running) => {}
                Some(state) => {
                    assert_eq!(state, State::Finished);
                    self.running = None;
                }
                None => self.running = None,
            }
        }
        self.pump(pool, task);
        self.running.is_none() && self.queue.is_empty()
    }
}

/// A task body that records its start, waits until `n` tasks are in flight
/// and reports the peak.
struct Body {
    starts: Arc<Mutex<Vec<u32>>>,
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    gate: Gate,
    rendezvous: usize,
}

impl Body {
    /// `rendezvous` is how many tasks have to be in flight before any of them
    /// may leave: `1` proves nothing overlaps, `n` proves `n` of them do.
    fn new(gate: Gate, rendezvous: usize) -> Self {
        Self {
            starts: Arc::new(Mutex::new(Vec::new())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            gate,
            rendezvous,
        }
    }

    fn task(&self, id: u32) -> Task {
        let starts = Arc::clone(&self.starts);
        let in_flight = Arc::clone(&self.in_flight);
        let peak = Arc::clone(&self.peak);
        let gate = self.gate.clone();
        let rendezvous = self.rendezvous;
        Box::new(move |_| {
            starts.lock().unwrap_or_else(PoisonError::into_inner).push(id);
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            gate.arrive();
            gate.wait_for(rendezvous);
            in_flight.fetch_sub(1, Ordering::SeqCst);
            id
        })
    }

    fn starts(&self) -> Vec<u32> {
        self.starts.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

#[test]
fn usage_ordered_keeps_each_source_serial_and_lets_sources_overlap() {
    let pool = Pool::new(config(4, 64, 1)).expect("pool");
    let body = Body::new(Gate::new(), 2);
    let mut sources = [Source::default(), Source::default()];
    for id in 0..16u32 {
        sources[(id % 2) as usize].queue.push_back(id);
    }
    // Both sources have work, so the first pair overlaps.
    for source in &mut sources {
        source.pump(&pool, |id| body.task(id));
    }
    body.gate.wait_for(2);

    loop {
        // Every source is polled: a short-circuit would leave one of them
        // un-pumped.
        let drained: Vec<bool> = sources
            .iter_mut()
            .map(|source| source.poll(&pool, |id| body.task(id)))
            .collect();
        if drained.into_iter().all(|one| one) {
            break;
        }
        thread::yield_now();
    }

    let starts = body.starts();
    let even: Vec<u32> = starts.iter().copied().filter(|id| id % 2 == 0).collect();
    let odd: Vec<u32> = starts.iter().copied().filter(|id| id % 2 == 1).collect();
    assert_eq!(even, (0..16).filter(|id| id % 2 == 0).collect::<Vec<_>>());
    assert_eq!(odd, (0..16).filter(|id| id % 2 == 1).collect::<Vec<_>>());
    // Two sources ran at the same time: the pool did not serialise them.
    assert_eq!(body.peak(), 2);
    pool.shutdown();
}

#[test]
fn usage_exclusive_never_overlaps_two_instances() {
    let pool = Pool::new(config(4, 64, 1)).expect("pool");
    let body = Body::new(Gate::new(), 1);
    // One gate for the whole target: the next instance is submitted when the
    // running one has ended, whatever source it belongs to.
    let mut target = Source::default();
    for id in 0..12u32 {
        target.queue.push_back(id);
    }
    loop {
        if target.poll(&pool, |id| body.task(id)) {
            break;
        }
        thread::yield_now();
    }
    assert_eq!(body.starts(), (0..12).collect::<Vec<_>>());
    assert_eq!(body.peak(), 1);
    pool.shutdown();
}

#[test]
fn usage_latest_supersedes_the_ticket_that_is_still_queued() {
    let pool = Pool::new(config(1, 8, 1)).expect("pool");
    let gate = Gate::new();
    let ran = Arc::new(Mutex::new(Vec::new()));

    let held = pool
        .submit_short(
            {
                let gate = gate.clone();
                move |_| gate.hold()
            },
            CancelToken::new(),
        )
        .expect("submit");
    gate.wait_for(1);

    // Three rounds of the same key arrive while the only worker is busy. The
    // caller cancels the ticket it queued before, then submits the new one.
    let mut latest = None;
    for round in 0..3u32 {
        if let Some(superseded) = latest.take() {
            assert_eq!(cancel(&pool, superseded), CancelOutcome::Queued);
        }
        let ran = Arc::clone(&ran);
        latest = Some(
            pool.submit_short(
                move |_| ran.lock().unwrap_or_else(PoisonError::into_inner).push(round),
                CancelToken::new(),
            )
            .expect("submit"),
        );
    }
    assert_eq!(pool.metrics().short_queued, 1, "only the newest round waits");

    gate.open();
    assert_eq!(done(&pool, held).state(), State::Finished);
    assert_eq!(done(&pool, latest.expect("a ticket")).state(), State::Finished);
    assert_eq!(*ran.lock().unwrap_or_else(PoisonError::into_inner), vec![2]);
    assert_eq!(pool.metrics().cancelled_queued, 2);
    pool.shutdown();
}

#[test]
fn usage_parallel_runs_every_submission_at_once() {
    let pool = Pool::new(config(4, 16, 1)).expect("pool");
    let gate = Gate::new();
    let peak = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));

    // Every task waits until all four are in flight: they can only finish
    // together if the pool really ran them at the same time.
    let mut tickets = Vec::new();
    for id in 0..4u32 {
        let gate = gate.clone();
        let peak = Arc::clone(&peak);
        let in_flight = Arc::clone(&in_flight);
        tickets.push(
            pool.submit_short(
                move |_| {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    gate.arrive();
                    gate.wait_for(4);
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    id
                },
                CancelToken::new(),
            )
            .expect("submit"),
        );
    }
    for (id, ticket) in tickets.into_iter().enumerate() {
        assert_eq!(done(&pool, ticket).into_value::<u32>(), Some(id as u32));
    }
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    pool.shutdown();
}
