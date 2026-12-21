//! A bounded resident worker pool with two lanes.
//!
//! The host starts one thread per program invocation and one forwarder thread
//! per model stream. This module is the alternative: a fixed number of short
//! workers behind a bounded queue, and a capped number of long workers for
//! tasks that block or run for a long time. Every worker thread is created at
//! most once and stays until [`Pool::shutdown`], so a warm pool never pays for
//! thread creation again.
//!
//! # What the pool does not know
//!
//! Ordering, "latest wins", concurrency limits and exclusivity belong to the
//! caller, which decides *before* it submits. A lane runs what it accepted in
//! submission order and never reorders, drops or serialises a task on its own.
//! `docs/POOL.md` shows the caller-side patterns that keep those semantics on
//! top of this API.
//!
//! # Cancellation
//!
//! Every task receives a [`CancelToken`]. The token passed to a submit call is
//! the parent: cancelling it cancels every ticket submitted with it. A ticket
//! has its own token on top of that, so [`Pool::cancel`] cancels one task
//! without touching its siblings. A task that is still queued when its token
//! is set never runs; a task that is already running leaves when it polls
//! [`CancelToken::cancelled`]. Neither path needs an idle worker, so both work
//! when every thread of the pool is busy.
//!
//! # Bounds
//!
//! Nothing queues without a limit. The short lane refuses a submit once its
//! queue is full, the long lane refuses one once every long thread is busy and
//! the cap is reached, and both refuse everything after
//! [`Pool::shutdown`]. Each refusal says why ([`SubmitError`]).
//!
//! # Example
//!
//! ```no_run
//! use hyperreactor_kernel::pool::{CancelToken, Pool, PoolConfig};
//!
//! let pool = Pool::new(PoolConfig { short_workers: 2, long_workers: 2, ..PoolConfig::default() })?;
//! let token = CancelToken::new();
//! let ticket = pool.submit_short(|token| token.cancelled(), token.clone())?;
//! let outcome = pool.poll(ticket)?;
//! pool.shutdown();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Identity of the pool that issued a ticket. Every pool of a process gets a
/// number of its own, so a ticket can never be used on a pool that did not
/// issue it.
static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

/// Which lane a task runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    /// Bounded callbacks. The workers exist from [`Pool::new`] on, in a fixed
    /// number, behind a queue of fixed capacity.
    Short,
    /// Long or blocking tasks. A thread is created when a task needs one, up
    /// to the cap, and stays; a lane whose threads are all busy refuses.
    Long,
}

/// The shape of a pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// Resident short workers, all started by [`Pool::new`].
    pub short_workers: usize,
    /// How many short tasks may wait behind the busy short workers. A submit
    /// beyond it is refused with [`SubmitError::PoolFull`].
    pub short_queue: usize,
    /// Upper bound of resident long threads. Zero closes the long lane.
    pub long_workers: usize,
    /// How long [`Pool::shutdown`] waits for a worker whose task ignores its
    /// token. The wait is bounded: a task that never leaves keeps its thread
    /// and is reported by [`ShutdownReport::threads_left`].
    pub shutdown_grace: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            short_workers: 4,
            short_queue: 64,
            long_workers: 8,
            shutdown_grace: Duration::from_secs(2),
        }
    }
}

/// Why a pool could not be built.
#[derive(Debug)]
pub enum PoolError {
    /// A pool needs at least one short worker.
    NoShortWorkers,
    /// A short worker thread could not be started.
    Spawn(std::io::Error),
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoShortWorkers => f.write_str("a pool needs at least one short worker"),
            Self::Spawn(error) => write!(f, "a short worker thread could not be started: {error}"),
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NoShortWorkers => None,
            Self::Spawn(error) => Some(error),
        }
    }
}

/// Why a submit was refused. Nothing is queued and no thread is created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Every worker of the lane is busy and the lane may not queue more:
    /// `workers` threads exist, `queued` tasks wait in front of them.
    PoolFull {
        /// The lane that refused.
        lane: Lane,
        /// Resident threads of that lane.
        workers: usize,
        /// Tasks already waiting in that lane.
        queued: usize,
    },
    /// The token handed to the submit was already cancelled.
    Cancelled,
    /// The pool is shutting down or already stopped.
    ShutDown,
    /// A long worker thread could not be created for this task.
    Spawn(String),
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolFull {
                lane,
                workers,
                queued,
            } => write!(
                f,
                "the {lane:?} lane is full: {workers} workers, {queued} queued"
            ),
            Self::Cancelled => f.write_str("the task was submitted with a cancelled token"),
            Self::ShutDown => f.write_str("the pool is shut down"),
            Self::Spawn(reason) => write!(f, "a long worker thread could not be started: {reason}"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Handle of one submitted task. A ticket belongs to the pool that issued it
/// for its whole life; every operation on a ticket checks that first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ticket {
    pool: u64,
    id: u64,
    lane: Lane,
}

impl Ticket {
    /// Identity of the pool that issued this ticket.
    pub fn pool_id(self) -> u64 {
        self.pool
    }

    /// Monotonic identifier within one pool.
    pub fn id(self) -> u64 {
        self.id
    }

    /// The lane the task was submitted to.
    pub fn lane(self) -> Lane {
        self.lane
    }
}

/// Why an operation on a ticket could not be served.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TicketError {
    /// The ticket was issued by another pool. Nothing was read, cancelled or
    /// forgotten: a pool only serves its own tickets.
    Foreign,
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Foreign => f.write_str("the ticket was issued by another pool"),
        }
    }
}

impl std::error::Error for TicketError {}

/// Where a task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// Waiting for a worker.
    Queued,
    /// On a worker.
    Running,
    /// The task returned.
    Finished,
    /// The task was cancelled before it started; it never ran.
    Cancelled,
    /// The task panicked. The worker survived.
    Panicked,
}

/// What [`Pool::poll`] reports. A terminal outcome is handed out once: the
/// ticket is retired and a later poll answers `Ok(None)`.
pub enum Outcome {
    /// Waiting for a worker.
    Queued,
    /// On a worker.
    Running,
    /// The task returned `value`. `cancelled` says whether its token was set
    /// by the time it returned, which is how a cooperative exit looks.
    Finished {
        /// What the task returned.
        value: Box<dyn Any + Send>,
        /// Whether the token was set when the task returned.
        cancelled: bool,
    },
    /// Cancelled while queued: the task never ran.
    Cancelled,
    /// The task panicked. The worker survived.
    Panicked(String),
}

impl Outcome {
    /// Where the task is.
    pub fn state(&self) -> State {
        match self {
            Self::Queued => State::Queued,
            Self::Running => State::Running,
            Self::Finished { .. } => State::Finished,
            Self::Cancelled => State::Cancelled,
            Self::Panicked(_) => State::Panicked,
        }
    }

    /// The value of a finished task, downcast to its type.
    pub fn into_value<T: 'static>(self) -> Option<T> {
        match self {
            Self::Finished { value, .. } => value.downcast::<T>().ok().map(|value| *value),
            _ => None,
        }
    }

    /// The value of a finished task, by reference.
    pub fn value_ref<T: 'static>(&self) -> Option<&T> {
        match self {
            Self::Finished { value, .. } => value.downcast_ref::<T>(),
            _ => None,
        }
    }
}

impl fmt::Debug for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Queued => f.write_str("Queued"),
            Self::Running => f.write_str("Running"),
            Self::Finished { value, cancelled } => f
                .debug_struct("Finished")
                .field("value_type", &(**value).type_id())
                .field("cancelled", cancelled)
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
            Self::Panicked(message) => f.debug_tuple("Panicked").field(message).finish(),
        }
    }
}

/// What [`Pool::cancel`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// This pool does not know this ticket: it was never issued, or it was
    /// already retired by a poll or by [`Pool::forget`]. A ticket of another
    /// pool is not `Unknown`: it is [`TicketError::Foreign`].
    Unknown,
    /// The task was taken out of its queue. It will never run.
    Queued,
    /// The task is on a worker. Its token is set; the task leaves when it
    /// polls it. Cancelling the same running task again returns `Running`
    /// again and counts it once.
    Running,
    /// The task had already ended.
    Finished,
}

/// What [`Pool::shutdown`] reclaimed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Queued tasks that were cancelled instead of run.
    pub queued_cancelled: usize,
    /// Worker threads that ended and were joined.
    pub threads_joined: usize,
    /// Worker threads that were still inside a task after the grace. They are
    /// left detached: a thread cannot be killed from the outside.
    pub threads_left: usize,
}

/// Counters of one pool. Depth and idle counts are sampled when the snapshot
/// is taken; everything else is monotonic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    /// Worker threads this pool ever started.
    pub threads_created: u64,
    /// Short workers, all started by [`Pool::new`].
    pub short_threads_created: u64,
    /// Long workers, started when a task needed one.
    pub long_threads_created: u64,
    /// Worker threads that ended.
    pub threads_exited: u64,
    /// Tasks waiting for a worker right now.
    pub queued: u64,
    /// Short tasks waiting right now.
    pub short_queued: u64,
    /// Long tasks waiting right now.
    pub long_queued: u64,
    /// Short workers parked right now.
    pub short_idle: u64,
    /// Long workers parked right now.
    pub long_idle: u64,
    /// The largest queue depth ever reached.
    pub queue_high_water: u64,
    /// Tasks accepted.
    pub submitted: u64,
    /// Tasks that reached a worker.
    pub started: u64,
    /// Tasks that ended on a worker, returned or panicked.
    pub finished: u64,
    /// Total time tasks spent between submit and the start of their body.
    pub queue_wait_ns: u64,
    /// Longest such time.
    pub queue_wait_max_ns: u64,
    /// Total time spent inside task bodies.
    pub run_ns: u64,
    /// Longest such time.
    pub run_max_ns: u64,
    /// Tasks cancelled before they started.
    pub cancelled_queued: u64,
    /// Tasks whose token was set while they were already running. A task is
    /// counted once, however often it is cancelled.
    pub cancelled_running: u64,
    /// Submits refused because a lane was full.
    pub rejected_full: u64,
    /// Submits refused because the pool was shut down.
    pub rejected_shutdown: u64,
    /// Submits refused because their token was already cancelled.
    pub rejected_cancelled: u64,
    /// Submits refused because a long thread could not be created.
    pub rejected_spawn: u64,
    /// Tasks that panicked.
    pub panicked: u64,
}

impl Metrics {
    /// Every refused submit.
    pub fn rejected(&self) -> u64 {
        self.rejected_full
            + self.rejected_shutdown
            + self.rejected_cancelled
            + self.rejected_spawn
    }

    /// Every task the pool cancelled, queued or running.
    pub fn cancelled(&self) -> u64 {
        self.cancelled_queued + self.cancelled_running
    }
}

/// A cooperative cancellation flag.
///
/// A token is cheap to clone and can be read from any thread. It can also
/// watch an outside source, which is how a host round's own cancellation
/// reaches a task:
///
/// ```no_run
/// # use hyperreactor_kernel::{pool::CancelToken, programs::Cancellation};
/// let round: Cancellation = Cancellation::default();
/// let token = CancelToken::from_source({
///     let round = round.clone();
///     move || round.cancelled()
/// });
/// ```
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<TokenState>,
}

struct TokenState {
    flag: AtomicBool,
    sources: Vec<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// A token nobody has cancelled.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TokenState {
                flag: AtomicBool::new(false),
                sources: Vec::new(),
            }),
        }
    }

    /// A token that is cancelled as soon as `source` says so. The source is
    /// polled on every read, never in the background.
    pub fn from_source(source: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(TokenState {
                flag: AtomicBool::new(false),
                sources: vec![Box::new(source)],
            }),
        }
    }

    /// A token that is cancelled when this one is, and independently of it.
    pub fn child(&self) -> Self {
        let parent = self.clone();
        Self::from_source(move || parent.cancelled())
    }

    /// Cancel this token. Clones see it at once; a task leaves when it polls.
    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::Release);
    }

    /// Whether this token, or anything it watches, is cancelled.
    pub fn cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::Acquire) || self.inner.sources.iter().any(|source| source())
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.cancelled())
            .finish()
    }
}

type Erased = Box<dyn Any + Send>;

struct Job {
    id: u64,
    token: CancelToken,
    task: Box<dyn FnOnce(CancelToken) -> Erased + Send>,
    submitted: Instant,
}

struct Entry {
    lane: Lane,
    phase: State,
    token: CancelToken,
    value: Option<Erased>,
    cancelled: bool,
    panic: Option<String>,
    /// Whether this task was already counted in `cancelled_running`, so that
    /// cancelling it again does not count it twice.
    cancel_counted: bool,
}

impl Entry {
    fn queued(lane: Lane, token: CancelToken) -> Self {
        Self {
            lane,
            phase: State::Queued,
            token,
            value: None,
            cancelled: false,
            panic: None,
            cancel_counted: false,
        }
    }

    fn into_outcome(self) -> Outcome {
        match self.phase {
            State::Queued => Outcome::Queued,
            State::Running => Outcome::Running,
            State::Finished => Outcome::Finished {
                value: self.value.unwrap_or_else(|| Box::new(())),
                cancelled: self.cancelled,
            },
            State::Cancelled => Outcome::Cancelled,
            State::Panicked => {
                Outcome::Panicked(self.panic.unwrap_or_else(|| "the task panicked".to_owned()))
            }
        }
    }
}

/// Everything the workers and the callers share.
struct Ledger {
    next_id: u64,
    short_queue: VecDeque<Job>,
    long_queue: VecDeque<Job>,
    /// Workers blocked on their condition variable right now.
    short_idle: usize,
    long_idle: usize,
    /// Long threads that exist. Never decreases, except when a thread could
    /// not be created after all.
    long_threads: usize,
    tickets: HashMap<u64, Entry>,
    shutdown: bool,
}

#[derive(Default)]
struct Counters {
    threads_created: AtomicU64,
    short_threads_created: AtomicU64,
    long_threads_created: AtomicU64,
    threads_exited: AtomicU64,
    queue_high_water: AtomicU64,
    submitted: AtomicU64,
    started: AtomicU64,
    finished: AtomicU64,
    queue_wait_ns: AtomicU64,
    queue_wait_max_ns: AtomicU64,
    run_ns: AtomicU64,
    run_max_ns: AtomicU64,
    cancelled_queued: AtomicU64,
    cancelled_running: AtomicU64,
    rejected_full: AtomicU64,
    rejected_shutdown: AtomicU64,
    rejected_cancelled: AtomicU64,
    rejected_spawn: AtomicU64,
    panicked: AtomicU64,
}

struct Shared {
    ledger: Mutex<Ledger>,
    short_cv: Condvar,
    long_cv: Condvar,
    /// Signalled when a ticket ends or a worker leaves.
    done_cv: Condvar,
    counters: Counters,
}

impl Shared {
    fn new() -> Self {
        Self {
            ledger: Mutex::new(Ledger {
                next_id: 1,
                short_queue: VecDeque::new(),
                long_queue: VecDeque::new(),
                short_idle: 0,
                long_idle: 0,
                long_threads: 0,
                tickets: HashMap::new(),
                shutdown: false,
            }),
            short_cv: Condvar::new(),
            long_cv: Condvar::new(),
            done_cv: Condvar::new(),
            counters: Counters::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn queue_mut(ledger: &mut Ledger, lane: Lane) -> &mut VecDeque<Job> {
        match lane {
            Lane::Short => &mut ledger.short_queue,
            Lane::Long => &mut ledger.long_queue,
        }
    }

    /// Take a queued job out of its lane, if it is still there.
    fn remove_queued(ledger: &mut Ledger, lane: Lane, id: u64) -> Option<Job> {
        let queue = Self::queue_mut(ledger, lane);
        let index = queue.iter().position(|job| job.id == id)?;
        queue.remove(index)
    }

    /// Cancel everything that waits, and set the token of everything that
    /// runs. Returns how many queued tasks were taken out and how many running
    /// tasks had their token set for the first time: a task is counted once,
    /// however often it is cancelled.
    fn cancel_everything(ledger: &mut Ledger, counters: &Counters) -> (usize, usize) {
        let mut queued = 0;
        for lane in [Lane::Short, Lane::Long] {
            let jobs: Vec<Job> = Self::queue_mut(ledger, lane).drain(..).collect();
            for job in jobs {
                job.token.cancel();
                if let Some(entry) = ledger.tickets.get_mut(&job.id) {
                    entry.phase = State::Cancelled;
                }
                counters.cancelled_queued.fetch_add(1, Ordering::Relaxed);
                queued += 1;
            }
        }
        let mut running = 0;
        for entry in ledger.tickets.values_mut() {
            if entry.phase == State::Running {
                entry.token.cancel();
                if !entry.cancel_counted {
                    entry.cancel_counted = true;
                    counters.cancelled_running.fetch_add(1, Ordering::Relaxed);
                    running += 1;
                }
            }
        }
        (queued, running)
    }
}

struct Inner {
    /// Identity of this pool, so that its tickets cannot be used on another.
    id: u64,
    config: PoolConfig,
    shared: Arc<Shared>,
    /// Only the owner side holds the handles; the workers hold `shared`, so
    /// there is no cycle and dropping the last [`Pool`] stops the workers.
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let handles = take_handles(&self.handles);
        stop(&self.shared, handles, self.config.shutdown_grace);
    }
}

fn take_handles(handles: &Mutex<Vec<JoinHandle<()>>>) -> Vec<JoinHandle<()>> {
    let mut guard = handles.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::take(&mut *guard)
}

/// Stop the pool: refuse new work, cancel what waits, set the token of what
/// runs, then wait a bounded time for the workers to leave and join them.
fn stop(shared: &Shared, handles: Vec<JoinHandle<()>>, grace: Duration) -> ShutdownReport {
    let queued_cancelled = {
        let mut ledger = shared.lock();
        ledger.shutdown = true;
        let (queued, _) = Shared::cancel_everything(&mut ledger, &shared.counters);
        shared.short_cv.notify_all();
        shared.long_cv.notify_all();
        queued
    };
    shared.done_cv.notify_all();

    let deadline = Instant::now() + grace;
    let all_left = {
        let mut ledger = shared.lock();
        loop {
            let exited = shared.counters.threads_exited.load(Ordering::Relaxed);
            let created = shared.counters.threads_created.load(Ordering::Relaxed);
            if exited >= created {
                break true;
            }
            let now = Instant::now();
            if now >= deadline {
                break false;
            }
            let (guard, _) = shared
                .done_cv
                .wait_timeout(ledger, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            ledger = guard;
        }
    };

    let mut threads_joined = 0;
    let mut threads_left = 0;
    for handle in handles {
        if all_left || handle.is_finished() {
            // The thread has ended, or is about to: joining it returns at once.
            let _ = handle.join();
            threads_joined += 1;
        } else {
            // Dropping the handle detaches the thread; it ends when its task
            // returns.
            threads_left += 1;
        }
    }
    ShutdownReport {
        queued_cancelled,
        threads_joined,
        threads_left,
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "the task panicked".to_owned()
    }
}

/// Take the next job of one lane, or `None` when the lane is closing.
fn next_job(shared: &Shared, lane: Lane) -> Option<Job> {
    let cv = match lane {
        Lane::Short => &shared.short_cv,
        Lane::Long => &shared.long_cv,
    };
    let mut ledger = shared.lock();
    loop {
        let next = match lane {
            Lane::Short => ledger.short_queue.pop_front(),
            Lane::Long => ledger.long_queue.pop_front(),
        };
        if let Some(job) = next {
            // Decided under the lock, so a cancel that returns `Queued` and a
            // token that was set while the job waited both keep it from running.
            if job.token.cancelled() || ledger.shutdown {
                if let Some(entry) = ledger.tickets.get_mut(&job.id) {
                    entry.phase = State::Cancelled;
                }
                shared
                    .counters
                    .cancelled_queued
                    .fetch_add(1, Ordering::Relaxed);
                shared.done_cv.notify_all();
                continue;
            }
            if let Some(entry) = ledger.tickets.get_mut(&job.id) {
                entry.phase = State::Running;
            }
            return Some(job);
        }
        if ledger.shutdown {
            return None;
        }
        match lane {
            Lane::Short => ledger.short_idle += 1,
            Lane::Long => ledger.long_idle += 1,
        }
        ledger = cv.wait(ledger).unwrap_or_else(PoisonError::into_inner);
        match lane {
            Lane::Short => ledger.short_idle -= 1,
            Lane::Long => ledger.long_idle -= 1,
        }
    }
}

fn run_job(shared: &Shared, job: Job) {
    let counters = &shared.counters;
    let started = Instant::now();
    let wait_ns = started.saturating_duration_since(job.submitted).as_nanos() as u64;
    counters.queue_wait_ns.fetch_add(wait_ns, Ordering::Relaxed);
    counters.queue_wait_max_ns.fetch_max(wait_ns, Ordering::Relaxed);
    counters.started.fetch_add(1, Ordering::Relaxed);

    let token = job.token.clone();
    let result = catch_unwind(AssertUnwindSafe(|| (job.task)(token.clone())));
    let run_ns = started.elapsed().as_nanos() as u64;
    counters.run_ns.fetch_add(run_ns, Ordering::Relaxed);
    counters.run_max_ns.fetch_max(run_ns, Ordering::Relaxed);
    counters.finished.fetch_add(1, Ordering::Relaxed);
    let cancelled = token.cancelled();

    let mut ledger = shared.lock();
    if let Some(entry) = ledger.tickets.get_mut(&job.id) {
        match result {
            Ok(value) => {
                entry.value = Some(value);
                entry.cancelled = cancelled;
                entry.phase = State::Finished;
            }
            Err(payload) => {
                entry.panic = Some(panic_message(payload.as_ref()));
                entry.phase = State::Panicked;
                counters.panicked.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    drop(ledger);
    shared.done_cv.notify_all();
}

fn worker(shared: Arc<Shared>, lane: Lane) {
    while let Some(job) = next_job(&shared, lane) {
        run_job(&shared, job);
    }
    shared.counters.threads_exited.fetch_add(1, Ordering::Relaxed);
    shared.done_cv.notify_all();
}

/// A bounded resident worker pool. Cloning a pool is cheap and shares its
/// workers, queues and metrics.
#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

impl Pool {
    /// Build a pool and start its short workers. The long lane starts no
    /// thread until a task needs one.
    ///
    /// The call returns as soon as the short workers are spawned, not when
    /// they are parked: a submit that follows immediately may therefore wait
    /// for a thread that is still starting. That is the cold start.
    pub fn new(config: PoolConfig) -> Result<Self, PoolError> {
        if config.short_workers == 0 {
            return Err(PoolError::NoShortWorkers);
        }
        let shared = Arc::new(Shared::new());
        let inner = Arc::new(Inner {
            id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            config,
            shared: Arc::clone(&shared),
            handles: Mutex::new(Vec::new()),
        });
        for index in 0..config.short_workers {
            let for_thread = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("hr-pool-short-{index}"))
                .spawn(move || worker(for_thread, Lane::Short))
                .map_err(PoolError::Spawn)?;
            shared.counters.threads_created.fetch_add(1, Ordering::Relaxed);
            shared
                .counters
                .short_threads_created
                .fetch_add(1, Ordering::Relaxed);
            inner
                .handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(handle);
        }
        Ok(Self { inner })
    }

    /// The shape this pool was built with.
    pub fn config(&self) -> PoolConfig {
        self.inner.config
    }

    /// Identity of this pool. Every clone shares it, and every ticket this
    /// pool issues carries it.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Reject a ticket of another pool. A ticket is only ever served by the
    /// pool that issued it, so a mix-up can never cancel or read the task of
    /// a different pool.
    fn own(&self, ticket: Ticket) -> Result<Ticket, TicketError> {
        if ticket.pool == self.inner.id {
            Ok(ticket)
        } else {
            Err(TicketError::Foreign)
        }
    }

    /// Run a bounded callback on a short worker.
    ///
    /// The task runs on one of the fixed short workers as soon as one is
    /// free, or after the tasks submitted before it. It is refused when every
    /// short worker is busy and the queue is full.
    pub fn submit_short<F, R>(&self, task: F, cancel: CancelToken) -> Result<Ticket, SubmitError>
    where
        F: FnOnce(CancelToken) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.submit(Lane::Short, task, cancel)
    }

    /// Run a long or blocking task on a long worker.
    ///
    /// The task gets a long thread of its own for as long as it runs. A new
    /// thread is started when every long thread is busy and the cap is not
    /// reached yet; otherwise the task is refused. A long task never waits
    /// behind another long task, and it never occupies a short worker.
    pub fn spawn_long<F, R>(&self, task: F, cancel: CancelToken) -> Result<Ticket, SubmitError>
    where
        F: FnOnce(CancelToken) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.submit(Lane::Long, task, cancel)
    }

    fn submit<F, R>(&self, lane: Lane, task: F, cancel: CancelToken) -> Result<Ticket, SubmitError>
    where
        F: FnOnce(CancelToken) -> R + Send + 'static,
        R: Send + 'static,
    {
        let inner = &self.inner;
        let shared = &inner.shared;
        let counters = &shared.counters;
        let token = cancel.child();
        let mut ledger = shared.lock();
        if ledger.shutdown {
            counters.rejected_shutdown.fetch_add(1, Ordering::Relaxed);
            return Err(SubmitError::ShutDown);
        }
        if token.cancelled() {
            counters.rejected_cancelled.fetch_add(1, Ordering::Relaxed);
            return Err(SubmitError::Cancelled);
        }
        let id = ledger.next_id;
        ledger.next_id += 1;
        let ticket = Ticket {
            pool: inner.id,
            id,
            lane,
        };
        let job = Job {
            id,
            token: token.clone(),
            task: Box::new(move |token| Box::new(task(token)) as Erased),
            submitted: Instant::now(),
        };

        let admitted = match lane {
            Lane::Short => {
                let idle = ledger.short_idle > 0;
                if !idle && ledger.short_queue.len() >= inner.config.short_queue {
                    None
                } else {
                    ledger.tickets.insert(id, Entry::queued(lane, token));
                    ledger.short_queue.push_back(job);
                    if idle {
                        shared.short_cv.notify_one();
                    }
                    Some(())
                }
            }
            Lane::Long => {
                if ledger.long_idle > 0 {
                    ledger.tickets.insert(id, Entry::queued(lane, token));
                    ledger.long_queue.push_back(job);
                    shared.long_cv.notify_one();
                    Some(())
                } else if ledger.long_threads < inner.config.long_workers {
                    ledger.long_threads += 1;
                    ledger.tickets.insert(id, Entry::queued(lane, token));
                    ledger.long_queue.push_back(job);
                    let index = ledger.long_threads - 1;
                    let shared_for_thread = Arc::clone(&inner.shared);
                    // Started under the lock: the new thread finds its first
                    // job in the queue and nothing else can race it.
                    let spawned = thread::Builder::new()
                        .name(format!("hr-pool-long-{index}"))
                        .spawn(move || worker(shared_for_thread, Lane::Long));
                    match spawned {
                        Ok(handle) => {
                            inner
                                .handles
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(handle);
                            counters.threads_created.fetch_add(1, Ordering::Relaxed);
                            counters
                                .long_threads_created
                                .fetch_add(1, Ordering::Relaxed);
                            Some(())
                        }
                        Err(error) => {
                            ledger.long_threads -= 1;
                            ledger.tickets.remove(&id);
                            let taken = ledger.long_queue.pop_back();
                            debug_assert!(taken.as_ref().is_some_and(|job| job.id == id));
                            drop(taken);
                            counters.rejected_spawn.fetch_add(1, Ordering::Relaxed);
                            return Err(SubmitError::Spawn(error.to_string()));
                        }
                    }
                } else {
                    None
                }
            }
        };

        match admitted {
            Some(()) => {
                let depth = ledger.short_queue.len() + ledger.long_queue.len();
                counters
                    .queue_high_water
                    .fetch_max(depth as u64, Ordering::Relaxed);
                counters.submitted.fetch_add(1, Ordering::Relaxed);
                Ok(ticket)
            }
            None => {
                let (workers, queued) = match lane {
                    Lane::Short => (inner.config.short_workers, ledger.short_queue.len()),
                    Lane::Long => (ledger.long_threads, ledger.long_queue.len()),
                };
                counters.rejected_full.fetch_add(1, Ordering::Relaxed);
                Err(SubmitError::PoolFull {
                    lane,
                    workers,
                    queued,
                })
            }
        }
    }

    /// Take the state of a task without blocking.
    ///
    /// A ticket that is still queued or running keeps its place in the pool.
    /// A ticket that has ended is retired: its outcome is returned once and a
    /// later poll answers `Ok(None)`. `Ok(None)` also answers for a ticket
    /// this pool never issued; a ticket of another pool is
    /// `Err(TicketError::Foreign)`.
    pub fn poll(&self, ticket: Ticket) -> Result<Option<Outcome>, TicketError> {
        let ticket = self.own(ticket)?;
        let mut ledger = self.inner.shared.lock();
        let phase = ledger.tickets.get(&ticket.id).map(|entry| entry.phase);
        match phase {
            None => Ok(None),
            Some(State::Queued) => Ok(Some(Outcome::Queued)),
            Some(State::Running) => Ok(Some(Outcome::Running)),
            Some(State::Finished | State::Cancelled | State::Panicked) => {
                let entry = ledger.tickets.remove(&ticket.id);
                Ok(entry.map(Entry::into_outcome))
            }
        }
    }

    /// Wait until a task ends, or until `timeout` passes, then poll it.
    ///
    /// This blocks the calling thread. A host loop polls instead; the wait is
    /// for callers that own a thread of their own, such as a test.
    pub fn wait(&self, ticket: Ticket, timeout: Duration) -> Result<Option<Outcome>, TicketError> {
        let ticket = self.own(ticket)?;
        let shared = &self.inner.shared;
        let deadline = Instant::now() + timeout;
        let mut ledger = shared.lock();
        loop {
            match ledger.tickets.get(&ticket.id).map(|entry| entry.phase) {
                None => return Ok(None),
                Some(State::Queued | State::Running) => {}
                Some(_) => break,
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = shared
                .done_cv
                .wait_timeout(ledger, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            ledger = guard;
        }
        drop(ledger);
        self.poll(ticket)
    }

    /// Cancel one task.
    ///
    /// A queued task is taken out of its queue and never runs. A running task
    /// has its token set and leaves when it polls it; cancelling it again
    /// sets the same token again and counts the task once. Neither case needs
    /// a free worker, so a pool with no idle thread still cancels.
    pub fn cancel(&self, ticket: Ticket) -> Result<CancelOutcome, TicketError> {
        let ticket = self.own(ticket)?;
        let shared = &self.inner.shared;
        let mut ledger = shared.lock();
        let Some(entry) = ledger.tickets.get(&ticket.id) else {
            return Ok(CancelOutcome::Unknown);
        };
        let lane = entry.lane;
        match entry.phase {
            State::Queued => {
                if let Some(job) = Shared::remove_queued(&mut ledger, lane, ticket.id) {
                    job.token.cancel();
                    if let Some(entry) = ledger.tickets.get_mut(&ticket.id) {
                        entry.phase = State::Cancelled;
                    }
                    shared
                        .counters
                        .cancelled_queued
                        .fetch_add(1, Ordering::Relaxed);
                    drop(ledger);
                    shared.done_cv.notify_all();
                    Ok(CancelOutcome::Queued)
                } else {
                    Ok(CancelOutcome::Unknown)
                }
            }
            State::Running => {
                let entry = ledger
                    .tickets
                    .get_mut(&ticket.id)
                    .expect("the entry was read above");
                entry.token.cancel();
                if !entry.cancel_counted {
                    entry.cancel_counted = true;
                    shared
                        .counters
                        .cancelled_running
                        .fetch_add(1, Ordering::Relaxed);
                }
                Ok(CancelOutcome::Running)
            }
            State::Finished | State::Cancelled | State::Panicked => Ok(CancelOutcome::Finished),
        }
    }

    /// Cancel every task the pool knows: queued tasks are taken out, running
    /// tasks have their token set. Returns how many tasks were cancelled; a
    /// task that was already cancelled is not counted again. The pool stays
    /// usable.
    pub fn cancel_all(&self) -> usize {
        let shared = &self.inner.shared;
        let mut ledger = shared.lock();
        let (queued, running) = Shared::cancel_everything(&mut ledger, &shared.counters);
        drop(ledger);
        shared.done_cv.notify_all();
        queued + running
    }

    /// Forget a ticket that has ended, dropping its outcome. Returns `false`
    /// for a ticket that is unknown, or that is still queued or running:
    /// cancel it first.
    pub fn forget(&self, ticket: Ticket) -> Result<bool, TicketError> {
        let ticket = self.own(ticket)?;
        let mut ledger = self.inner.shared.lock();
        match ledger.tickets.get(&ticket.id).map(|entry| entry.phase) {
            Some(State::Finished | State::Cancelled | State::Panicked) => {
                ledger.tickets.remove(&ticket.id);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// A snapshot of the counters.
    pub fn metrics(&self) -> Metrics {
        let shared = &self.inner.shared;
        let counters = &shared.counters;
        let ledger = shared.lock();
        Metrics {
            threads_created: counters.threads_created.load(Ordering::Relaxed),
            short_threads_created: counters.short_threads_created.load(Ordering::Relaxed),
            long_threads_created: counters.long_threads_created.load(Ordering::Relaxed),
            threads_exited: counters.threads_exited.load(Ordering::Relaxed),
            queued: (ledger.short_queue.len() + ledger.long_queue.len()) as u64,
            short_queued: ledger.short_queue.len() as u64,
            long_queued: ledger.long_queue.len() as u64,
            short_idle: ledger.short_idle as u64,
            long_idle: ledger.long_idle as u64,
            queue_high_water: counters.queue_high_water.load(Ordering::Relaxed),
            submitted: counters.submitted.load(Ordering::Relaxed),
            started: counters.started.load(Ordering::Relaxed),
            finished: counters.finished.load(Ordering::Relaxed),
            queue_wait_ns: counters.queue_wait_ns.load(Ordering::Relaxed),
            queue_wait_max_ns: counters.queue_wait_max_ns.load(Ordering::Relaxed),
            run_ns: counters.run_ns.load(Ordering::Relaxed),
            run_max_ns: counters.run_max_ns.load(Ordering::Relaxed),
            cancelled_queued: counters.cancelled_queued.load(Ordering::Relaxed),
            cancelled_running: counters.cancelled_running.load(Ordering::Relaxed),
            rejected_full: counters.rejected_full.load(Ordering::Relaxed),
            rejected_shutdown: counters.rejected_shutdown.load(Ordering::Relaxed),
            rejected_cancelled: counters.rejected_cancelled.load(Ordering::Relaxed),
            rejected_spawn: counters.rejected_spawn.load(Ordering::Relaxed),
            panicked: counters.panicked.load(Ordering::Relaxed),
        }
    }

    /// Whether [`Pool::shutdown`] has been called.
    pub fn is_shut_down(&self) -> bool {
        self.inner.shared.lock().shutdown
    }

    /// Stop the pool with the configured grace.
    pub fn shutdown(&self) -> ShutdownReport {
        self.shutdown_with(self.inner.config.shutdown_grace)
    }

    /// Stop the pool: refuse new work, cancel what waits, set the token of
    /// what runs, wait at most `grace` for the workers to leave and join
    /// them. A worker that is still inside a task after the grace is left
    /// detached and reported.
    pub fn shutdown_with(&self, grace: Duration) -> ShutdownReport {
        let handles = take_handles(&self.inner.handles);
        stop(&self.inner.shared, handles, grace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::programs::Cancellation;

    /// The bridge a host round uses: the kernel's own token reaches a pool
    /// task through `from_source`.
    #[test]
    fn a_round_cancellation_reaches_a_pool_token() {
        let round = Cancellation::default();
        let token = CancelToken::from_source({
            let round = round.clone();
            move || round.cancelled()
        });
        let child = token.child();
        assert!(!token.cancelled() && !child.cancelled());
        round.cancel();
        assert!(token.cancelled() && child.cancelled());
    }
}
