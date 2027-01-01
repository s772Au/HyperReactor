//! HTTP transport core: the backend seam, single-flight lanes and the worker
//! thread that runs one request.
//!
//! A *lane* owns one backend and runs at most one request at a time. Lanes
//! give two things a single shared client cannot:
//!
//! * connection reuse — a backend keeps its connection between the requests
//!   that run on its lane, and a new request prefers the lane that was idle
//!   most recently;
//! * single-request cancellation — cancelling shuts down exactly the backend
//!   of the lane that runs the request, which unblocks a read stuck on a
//!   silent server without touching any other request.
//!
//! Every lease of a lane carries a generation. An interrupt only takes
//! effect while its lease is still the lane's current one, so a cancel that
//! arrives late can never hit the next request on the same lane.
//!
//! Nothing here knows about ureq. The backend is a trait, so the lane and
//! cancellation logic can be exercised with an in-memory backend.

use super::{
    CancelToken, DispatchRequest, EventSink, ModelRequest, ModelTransport, ProviderConfig, PumpOptions, Secret,
    StreamEnd, TransportError, TransportEvent, pump,
    request::{Body, dispatch_body},
    sanitize,
};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    io::{ErrorKind, Read},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_DETAIL_CHARS: usize = 200;
const MAX_RESIDENT_WORKERS: usize = 32;

/// An immutable encoded request body, cheap to clone and shared only within
/// one transport's bounded encoded-body cache. It deliberately contains no
/// URL, authorization header or credential; every HttpRequest composes those
/// fields fresh. `Arc<String>` moves the freshly encoded String onto the
/// shared allocation without copying its multi-megabyte payload.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpBody(Arc<String>);

impl HttpBody {
    pub(crate) fn new(body: String) -> Self {
        Self(Arc::new(body))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for HttpBody {
    fn from(body: String) -> Self {
        Self::new(body)
    }
}

impl From<&str> for HttpBody {
    fn from(body: &str) -> Self {
        Self::new(body.to_owned())
    }
}

impl std::ops::Deref for HttpBody {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for HttpBody {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for HttpBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for HttpBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HttpBody").field(&self.len()).finish()
    }
}

// Keep a small recent set so alternating model/image requests can reuse their
// immutable encoded bodies without retaining an unbounded amount of memory.
const ENCODED_BODY_CACHE_CAPACITY: usize = 8;
/// Keep the count bound and a byte bound. A single encoded multimodal request
/// can be much larger than the entry count suggests.
const ENCODED_BODY_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Exact cache key: the complete ModelRequest plus every shared slot's
/// position and weak immutable-origin identity. Equality is never a hash and
/// never compares URL bytes: the live Arc identity proves the same prepared
/// block + index, while the request equality covers every other field
/// (model/provider/input/tools/instructions/effort/order/detail/etc.).
struct BodyCacheKey {
    request: ModelRequest,
    slots: super::dispatch::ImageSlotsKey,
}

impl BodyCacheKey {
    fn matches(&self, request: &ModelRequest, slots: &super::dispatch::ImageSlotsKey) -> bool {
        self.request == *request && self.slots.matches(slots)
    }
}

/// Bounded FIFO of encoded bodies, private to one HttpTransport (shared by its
/// clones/workers). Only immutable bodies are retained; the key's slot origins
/// are Weak so an entry never prolongs prepared-image lifetime. The cache
/// stores no credentials/headers.
struct EncodedBodyCache {
    entries: Mutex<Vec<(BodyCacheKey, HttpBody)>>,
    hits: AtomicU64,
    misses: AtomicU64,
    inserts: AtomicU64,
    evictions: AtomicU64,
}

impl EncodedBodyCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            inserts: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    fn lookup(&self, request: &ModelRequest, slots: &super::dispatch::ImageSlotsKey) -> Option<HttpBody> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let found = entries
            .iter()
            .find(|(key, _)| key.matches(request, slots))
            .map(|(_, body)| body.clone());
        // Opt-in diagnostics only: these counters never change what the cache
        // returns. Misses count cache-eligible lookups that found no body;
        // uncertified/plain requests never reach this cache at all.
        if found.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    fn insert(&self, request: ModelRequest, slots: super::dispatch::ImageSlotsKey, body: HttpBody) {
        // Never retain one encoded body larger than the cache's byte budget.
        // The request still proceeds with this body; it simply misses the
        // reuse cache on the next dispatch.
        if body.len() > ENCODED_BODY_CACHE_MAX_BYTES {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        // A fresh miss replaces an equal key rather than retaining duplicate
        // bodies, then evicts the oldest entries at both fixed bounds.
        let mut removed = 0u64;
        entries.retain(|(key, _)| {
            let keep = !key.matches(&request, &slots);
            if !keep {
                removed += 1;
            }
            keep
        });
        entries.push((BodyCacheKey { request, slots }, body));
        let mut resident_bytes = entries
            .iter()
            .fold(0usize, |total, (_, body)| total.saturating_add(body.len()));
        while entries.len() > ENCODED_BODY_CACHE_CAPACITY
            || resident_bytes > ENCODED_BODY_CACHE_MAX_BYTES
        {
            let (_, evicted) = entries.remove(0);
            resident_bytes = resident_bytes.saturating_sub(evicted.len());
            removed += 1;
        }
        self.inserts.fetch_add(1, Ordering::Relaxed);
        if removed > 0 {
            self.evictions.fetch_add(removed, Ordering::Relaxed);
        }
    }
}

/// One POST to the Responses endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    /// Complete `Authorization` header value.
    pub authorization: String,
    pub accept: Option<String>,
    /// JSON request body, immutable and cheap to clone.
    pub body: HttpBody,
}

impl HttpRequest {
    fn encode(
        provider: &ProviderConfig,
        authorization: &Secret,
        body: Body<'_>,
    ) -> Result<Self, HttpFailure> {
        let encoded = HttpBody::new(
            super::dispatch::encode(&body)
                .map_err(|_| HttpFailure::other("cannot encode request"))?,
        );
        Ok(Self::from_encoded(provider, authorization, encoded))
    }

    fn from_encoded(provider: &ProviderConfig, authorization: &Secret, body: HttpBody) -> Self {
        Self {
            url: provider.endpoint.clone(),
            authorization: authorization.expose().to_owned(),
            accept: provider
                .accept_event_stream
                .then(|| "text/event-stream".to_owned()),
            body,
        }
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("url", &self.url)
            .field("authorization", &"<redacted>")
            .field("accept", &self.accept)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpFailureKind {
    Status,
    Connect,
    Timeout,
    Other,
}

/// Why a backend could not start a response. `detail` must not contain the
/// credential; the ureq backend redacts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpFailure {
    pub kind: HttpFailureKind,
    pub status: Option<u16>,
    pub detail: String,
}

impl HttpFailure {
    pub fn status(code: u16, detail: impl Into<String>) -> Self {
        Self {
            kind: HttpFailureKind::Status,
            status: Some(code),
            detail: detail.into(),
        }
    }

    pub fn connect(detail: impl Into<String>) -> Self {
        Self {
            kind: HttpFailureKind::Connect,
            status: None,
            detail: detail.into(),
        }
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self {
            kind: HttpFailureKind::Timeout,
            status: None,
            detail: detail.into(),
        }
    }

    pub fn other(detail: impl Into<String>) -> Self {
        Self {
            kind: HttpFailureKind::Other,
            status: None,
            detail: detail.into(),
        }
    }
}

impl From<HttpFailure> for TransportError {
    fn from(failure: HttpFailure) -> Self {
        let detail = sanitize(&failure.detail, MAX_DETAIL_CHARS);
        match failure.kind {
            HttpFailureKind::Status => Self::Http {
                status: failure.status.unwrap_or(0),
                detail: (!detail.is_empty()).then_some(detail),
            },
            HttpFailureKind::Connect => Self::Connect(detail),
            HttpFailureKind::Timeout => Self::Timeout("request"),
            HttpFailureKind::Other => Self::Backend(detail),
        }
    }
}

/// The HTTP client of one lane.
pub trait HttpBackend: Send + Sync + 'static {
    /// Sends the request and returns a reader over the raw response body.
    /// The caller reads and drops the reader on the calling thread; dropping
    /// it closes the read end.
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure>;

    /// Elapsed microseconds inside the connector of the last successful
    /// open on this exclusive lane. None on reuse, proxy or no measurement.
    fn direct_connect_us(&self) -> Option<u64> {
        None
    }

    /// Closes every connection this backend holds, including the one of a
    /// request in flight. Called from another thread; must return promptly
    /// and must make a blocked or later read return.
    fn interrupt(&self);
}

// A backend is an extension point. An unwind must leave the request able to
// return its lane and acknowledge cancellation. Never forward a panic payload
// to the event stream or reuse a backend that unwound.
fn backend_call<T>(call: impl FnOnce() -> T) -> Result<T, HttpFailure> {
    catch_unwind(AssertUnwindSafe(call)).map_err(|_| HttpFailure::other("HTTP backend panicked"))
}

fn interrupt_backend(backend: Arc<dyn HttpBackend>) {
    // The lane has already been marked interrupted or removed. A failed
    // interrupt cannot acknowledge a worker that is still reading.
    let _ = backend_call(move || backend.interrupt());
}

/// Builds one independent backend per reserved lane. Calls for different
/// lanes can overlap and never hold the shared lane lock.
pub type BackendFactory = Arc<dyn Fn() -> Box<dyn HttpBackend> + Send + Sync>;

/// Bounds of the lane pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneLimits {
    /// Lanes that may exist at once, each running one request. A request
    /// that finds every lane busy waits.
    pub max_lanes: usize,
    /// Idle lanes kept for reuse. Older idle lanes are shut down.
    pub max_idle_lanes: usize,
    /// How long a request waits for a lane before it fails as busy.
    pub acquire_timeout: Duration,
}

impl Default for LaneLimits {
    fn default() -> Self {
        Self {
            max_lanes: 16,
            max_idle_lanes: 4,
            acquire_timeout: Duration::from_secs(2),
        }
    }
}

/// Counters of a transport, for diagnostics and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportStats {
    pub requests: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub lanes_created: u64,
    pub lanes_reused: u64,
    pub lanes_discarded: u64,
    /// Cache-eligible encoded-body lookups that reused an immutable body.
    pub cache_hits: u64,
    /// Cache-eligible encoded-body lookups that had to encode freshly.
    pub cache_misses: u64,
    /// Freshly encoded bodies inserted into the bounded cache.
    pub cache_inserts: u64,
    /// Entries removed to keep the cache at its bound (including a same-key
    /// replacement on an insert).
    pub cache_evictions: u64,
    /// Transport workers admitted but not yet returned to the pool.
    pub in_flight: u64,
    /// Lanes currently leased by a request.
    pub lanes_busy: u64,
}

#[derive(Default)]
struct Counters {
    requests: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    lanes_created: AtomicU64,
    lanes_reused: AtomicU64,
    lanes_discarded: AtomicU64,
    in_flight: AtomicU64,
}

impl Counters {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn record_end(&self, end: StreamEnd) {
        match end {
            StreamEnd::Completed => Self::bump(&self.completed),
            StreamEnd::Failed(_) => Self::bump(&self.failed),
            StreamEnd::Cancelled => Self::bump(&self.cancelled),
            StreamEnd::Closed => {}
        }
    }
}

struct Lane {
    id: u64,
    backend: Arc<dyn HttpBackend>,
    /// Generation of the lease that currently owns the lane.
    lease: u64,
    busy: bool,
    finished: bool,
    interrupted: bool,
    last_used: Instant,
}

/// One request's hold on a lane.
struct Lease {
    id: u64,
    /// Distinguishes this lease from every earlier or later one on the lane.
    lease: u64,
    backend: Arc<dyn HttpBackend>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcquireError {
    Cancelled,
    FactoryPanicked,
    Busy { lanes: usize, waited: Duration },
}

impl AcquireError {
    fn into_transport_error(self) -> TransportError {
        match self {
            Self::Cancelled => TransportError::Backend("cancelled while waiting for a lane".into()),
            Self::FactoryPanicked => TransportError::Backend("HTTP backend factory panicked".into()),
            Self::Busy { lanes, waited } => TransportError::Busy {
                lanes,
                waited_ms: waited.as_millis() as u64,
            },
        }
    }
}

struct Pool {
    lanes: Vec<Lane>,
    // A thread can be in only one blocking acquire at a time. Each wait
    // has its own channel, even if the same thread handles another job.
    waiters: HashMap<thread::ThreadId, mpsc::SyncSender<()>>,
    // Factories run outside the lock but already own capacity. This also
    // covers synchronous prewarm, which has no worker admission guard.
    creating: usize,
    limits: LaneLimits,
}

enum LaneChoice {
    Reuse(usize),
    Create,
    Busy(usize),
}

impl Pool {
    fn choose_lane(&self) -> LaneChoice {
        // A runtime limit reduction can leave an idle lane even when all
        // current capacity is assigned. Count existing leases and factory
        // reservations before granting either reuse or creation.
        let mut active = self.creating;
        let mut idle: Option<usize> = None;
        for (index, lane) in self.lanes.iter().enumerate() {
            if lane.busy {
                active += 1;
            } else if idle.is_none_or(|i| lane.last_used >= self.lanes[i].last_used) {
                idle = Some(index);
            }
        }
        if active >= self.limits.max_lanes.max(1) {
            LaneChoice::Busy(active)
        } else if let Some(index) = idle {
            LaneChoice::Reuse(index)
        } else {
            LaneChoice::Create
        }
    }

    fn idle(&self) -> bool {
        self.creating == 0 && self.lanes.iter().all(|lane| !lane.busy)
    }
}

struct Lanes {
    make: BackendFactory,
    inner: Mutex<Pool>,
    /// Notified after a worker exits and returns its lane, so diagnostics can
    /// wait for the transport to become quiescent.
    idle: Condvar,
    next_id: AtomicU64,
    next_lease: AtomicU64,
    counters: Counters,
}

impl Lanes {
    fn lock(&self) -> MutexGuard<'_, Pool> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Snapshot the current waiters before releasing the pool. As with a
    // condition variable, each of them rechecks admission under the lock.
    fn signal_capacity(mut pool: MutexGuard<'_, Pool>) {
        if pool.waiters.is_empty() {
            return;
        }
        let waiters = std::mem::take(&mut pool.waiters);
        drop(pool);
        for wake in waiters.into_values() {
            let _ = wake.try_send(());
        }
    }

    /// Leases the most recently used idle lane, or a new one. When every
    /// lane is busy and the pool is full, waits for a lane to be freed
    /// until `acquire_timeout` runs out.
    fn acquire(&self, cancel: &CancelToken) -> Result<Lease, AcquireError> {
        let start = Instant::now();
        let mut pool = self.lock();
        let timeout = pool.limits.acquire_timeout;
        let deadline = start
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        loop {
            if cancel.is_cancelled() {
                return Err(AcquireError::Cancelled);
            }
            let index = match pool.choose_lane() {
                LaneChoice::Reuse(index) => {
                    Counters::bump(&self.counters.lanes_reused);
                    index
                }
                LaneChoice::Create => {
                    // A slow factory must not block other leases' interrupt
                    // hooks, lane returns, timeouts or diagnostics.
                    pool.creating += 1;
                    drop(pool);
                    let made = backend_call(|| Arc::<dyn HttpBackend>::from((self.make)()));
                    pool = self.lock();
                    pool.creating -= 1;
                    let Ok(backend) = made else {
                        Self::signal_capacity(pool);
                        self.idle.notify_all();
                        return Err(AcquireError::FactoryPanicked);
                    };
                    pool.lanes.push(Lane {
                        id: self.next_id.fetch_add(1, Ordering::Relaxed),
                        backend,
                        lease: 0,
                        busy: true,
                        finished: false,
                        interrupted: false,
                        last_used: Instant::now(),
                    });
                    Counters::bump(&self.counters.lanes_created);
                    pool.lanes.len() - 1
                }
                LaneChoice::Busy(active) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(AcquireError::Busy {
                            lanes: active,
                            waited: timeout,
                        });
                    }
                    // Register both signals before releasing the pool. A
                    // single buffered wake survives the gap before recv.
                    // Cancel only signals this waiter and takes no pool lock.
                    let (wake, ready) = mpsc::sync_channel(1);
                    let interrupt = wake.clone();
                    let hook = cancel
                        .arm(move || {
                            let _ = interrupt.try_send(());
                        })
                        .ok_or(AcquireError::Cancelled)?;
                    let id = thread::current().id();
                    pool.waiters.insert(id, wake);
                    drop(pool);
                    let _ = ready.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                    cancel.disarm(hook);
                    pool = self.lock();
                    pool.waiters.remove(&id);
                    // A release or limit increase while reacquiring the
                    // lock cannot extend the original admission budget.
                    if Instant::now() >= deadline && !cancel.is_cancelled() {
                        return Err(AcquireError::Busy {
                            lanes: active,
                            waited: timeout,
                        });
                    }
                    continue;
                }
            };
            let lease = self.next_lease.fetch_add(1, Ordering::Relaxed);
            let lane = &mut pool.lanes[index];
            lane.busy = true;
            lane.finished = false;
            lane.interrupted = false;
            lane.lease = lease;
            return Ok(Lease {
                id: lane.id,
                lease,
                backend: lane.backend.clone(),
            });
        }
    }

    /// Returns a leased lane. A lane is kept only when its last request ended
    /// cleanly; otherwise it is shut down and removed. Idle lanes beyond the
    /// cap are shut down, oldest first.
    fn finish(&self, id: u64, reusable: bool) {
        let mut discard = Vec::new();
        {
            let mut pool = self.lock();
            let Some(index) = pool.lanes.iter().position(|lane| lane.id == id) else {
                return;
            };
            if reusable && !pool.lanes[index].interrupted {
                pool.lanes[index].busy = false;
                pool.lanes[index].finished = true;
                pool.lanes[index].last_used = Instant::now();
                let mut idle: Vec<usize> = pool
                    .lanes
                    .iter()
                    .enumerate()
                    .filter(|(_, lane)| !lane.busy)
                    .map(|(index, _)| index)
                    .collect();
                idle.sort_by_key(|&index| pool.lanes[index].last_used);
                let excess = idle.len().saturating_sub(pool.limits.max_idle_lanes);
                // Every removal shifts the positions behind it, so the
                // doomed lanes have to go from the highest position down.
                // Time order is not position order.
                let mut doomed: Vec<usize> = idle[..excess].to_vec();
                doomed.sort_unstable_by(|a, b| b.cmp(a));
                for index in doomed {
                    discard.push(pool.lanes.remove(index));
                }
            } else {
                discard.push(pool.lanes.remove(index));
            }
            Self::signal_capacity(pool);
        }
        for lane in discard {
            Counters::bump(&self.counters.lanes_discarded);
            interrupt_backend(lane.backend);
        }
    }

    /// Marks the lane of a cancelled request for shutdown. Returns `false`
    /// unless the lane is still held by that exact lease, so that a late
    /// cancel can never interrupt the next request on it.
    fn interrupt_current(&self, id: u64, lease: u64) -> bool {
        let mut pool = self.lock();
        match pool.lanes.iter_mut().find(|lane| lane.id == id) {
            Some(lane) if lane.busy && !lane.finished && lane.lease == lease => {
                lane.interrupted = true;
                true
            }
            _ => false,
        }
    }
}

/// Streaming transport over an HTTP backend.
#[derive(Clone)]
pub struct HttpTransport {
    provider: ProviderConfig,
    authorization: Secret,
    lanes: Arc<Lanes>,
    options: PumpOptions,
    bodies: Arc<EncodedBodyCache>,
    workers: Arc<TransportWorkerOwner>,
}

type DispatchJob = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct WorkerPoolState {
    queue: VecDeque<DispatchJob>,
    idle_waiting: usize,
    pending_wakes: usize,
    active_jobs: usize,
    closed: bool,
}

struct TransportWorkers {
    state: Mutex<WorkerPoolState>,
    wake: Condvar,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

struct TransportWorkerOwner {
    pool: Arc<TransportWorkers>,
}

impl Drop for TransportWorkerOwner {
    fn drop(&mut self) {
        self.pool.shutdown();
    }
}

struct JobGuard<'a>(&'a TransportWorkers);

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active_jobs = state.active_jobs.saturating_sub(1);
    }
}

impl TransportWorkers {
    fn new() -> Self {
        Self {
            state: Mutex::new(WorkerPoolState::default()),
            wake: Condvar::new(),
            threads: Mutex::new(Vec::new()),
        }
    }

    fn run_worker(pool: &Arc<Self>, mut next: Option<DispatchJob>) {
        loop {
            if let Some(job) = next.take() {
                let _guard = JobGuard(pool);
                job();
            }
            let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(job) = state.queue.pop_front() {
                    state.pending_wakes = state.pending_wakes.saturating_sub(1);
                    next = Some(job);
                    break;
                }
                if state.closed || state.idle_waiting >= MAX_RESIDENT_WORKERS {
                    return;
                }
                state.idle_waiting += 1;
                state = pool
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                state.idle_waiting -= 1;
            }
        }
    }

    fn submit(pool: &Arc<Self>, job: DispatchJob) -> Result<(), std::io::Error> {
        {
            let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.closed && state.idle_waiting > state.pending_wakes {
                state.active_jobs += 1;
                state.pending_wakes += 1;
                state.queue.push_back(job);
                drop(state);
                pool.wake.notify_one();
                return Ok(());
            }
            state.active_jobs += 1;
        }
        let worker_pool = Arc::clone(pool);
        let spawned = thread::Builder::new()
            .name("hr-transport".into())
            .spawn(move || Self::run_worker(&worker_pool, Some(job)));
        match spawned {
            Ok(handle) => {
                let mut threads = pool.threads.lock().unwrap_or_else(PoisonError::into_inner);
                if threads.len() >= MAX_RESIDENT_WORKERS {
                    threads.retain(|existing| !existing.is_finished());
                }
                threads.push(handle);
                Ok(())
            }
            Err(err) => {
                let mut state = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.active_jobs = state.active_jobs.saturating_sub(1);
                Err(err)
            }
        }
    }

    fn shutdown(&self) {
        let should_join = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.closed = true;
            self.wake.notify_all();
            state.active_jobs == 0
        };
        if should_join {
            let handles = {
                let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut *threads)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }
}

impl HttpTransport {
    /// Builds a transport on backends produced by `make`, one per lane. The
    /// credential is sent as `Authorization: Bearer <key>` and is never read
    /// from the environment.
    pub fn with_backend(provider: ProviderConfig, key: &str, make: BackendFactory) -> Self {
        Self {
            provider,
            authorization: Secret::bearer(key),
            lanes: Arc::new(Lanes {
                make,
                inner: Mutex::new(Pool {
                    lanes: Vec::new(),
                    waiters: HashMap::new(),
                    creating: 0,
                    limits: LaneLimits::default(),
                }),
                idle: Condvar::new(),
                next_id: AtomicU64::new(1),
                next_lease: AtomicU64::new(1),
                counters: Counters::default(),
            }),
            options: PumpOptions::default(),
            bodies: Arc::new(EncodedBodyCache::new()),
            workers: Arc::new(TransportWorkerOwner {
                pool: Arc::new(TransportWorkers::new()),
            }),
        }
    }

    /// Builds a transport on ureq. One `ureq::Agent` per lane.
    #[cfg(feature = "ureq")]
    pub fn ureq(provider: ProviderConfig, key: &str) -> Self {
        let make: BackendFactory = Arc::new({
            let provider = provider.clone();
            move || Box::new(super::UreqBackend::new(&provider)) as Box<dyn HttpBackend>
        });
        Self::with_backend(provider, key, make)
    }

    pub fn with_pump_options(mut self, options: PumpOptions) -> Self {
        self.options = options;
        self
    }

    /// Update admission limits without revoking current leases or factories.
    /// Existing waiters keep their deadlines and recheck the new capacity.
    pub fn with_lane_limits(self, limits: LaneLimits) -> Self {
        let mut pool = self.lanes.lock();
        pool.limits = limits;
        Lanes::signal_capacity(pool);
        self
    }

    pub fn lane_limits(&self) -> LaneLimits {
        self.lanes.lock().limits
    }

    pub fn provider(&self) -> &ProviderConfig {
        &self.provider
    }

    pub fn stats(&self) -> TransportStats {
        let c = &self.lanes.counters;
        let busy = self.lanes.lock().lanes.iter().filter(|lane| lane.busy).count() as u64;
        TransportStats {
            requests: c.requests.load(Ordering::Relaxed),
            completed: c.completed.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
            cancelled: c.cancelled.load(Ordering::Relaxed),
            lanes_created: c.lanes_created.load(Ordering::Relaxed),
            lanes_reused: c.lanes_reused.load(Ordering::Relaxed),
            lanes_discarded: c.lanes_discarded.load(Ordering::Relaxed),
            cache_hits: self.bodies.hits.load(Ordering::Relaxed),
            cache_misses: self.bodies.misses.load(Ordering::Relaxed),
            cache_inserts: self.bodies.inserts.load(Ordering::Relaxed),
            cache_evictions: self.bodies.evictions.load(Ordering::Relaxed),
            in_flight: c.in_flight.load(Ordering::Acquire),
            lanes_busy: busy,
        }
    }

    /// Non-blocking diagnostic: no transport worker is admitted or running
    /// and every lane is idle. Does not include archive/device work.
    pub fn quiescent(&self) -> bool {
        let pool = self.lanes.lock();
        self.lanes.counters.in_flight.load(Ordering::Acquire) == 0 && pool.idle()
    }

    /// Wait until no transport worker is admitted or running and every lane is
    /// idle, or until `timeout` elapses. Returns whether the transport was
    /// quiescent. A wait timeout is not an error; it is a diagnostic result.
    /// The wait is woken by the worker's exit and lane return; it does not
    /// sleep for a fixed period.
    pub fn wait_quiescent(&self, timeout: Duration) -> bool {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return self.quiescent();
        };
        let mut pool = self.lanes.lock();
        loop {
            if self.lanes.counters.in_flight.load(Ordering::Acquire) == 0 && pool.idle() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            pool = self
                .lanes
                .idle
                .wait_timeout(pool, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Sends one minimal request (`max_output_tokens: 1`, no tools) so that a
    /// lane holds a warm connection for the next real request. Blocks the
    /// caller; run it off the kernel thread. A prewarm that cannot complete
    /// is an error, never a panic.
    pub fn prewarm(&self, model: &str, effort: Option<&str>) -> Result<(), TransportError> {
        let request = ModelRequest {
            model: model.to_owned(),
            provider: self.provider.name.clone(),
            input: vec![json!({"role": "user", "content": "ping"})],
            tools: None,
            tool_choice: None,
            instructions: None,
            effort: effort.map(str::to_owned),
            max_output: Some(1),
            stream: true,
        };
        let body = dispatch_body(&self.provider, &request)?;
        let post = HttpRequest::encode(&self.provider, &self.authorization, body)?;
        let lease = self
            .lanes
            .acquire(&CancelToken::new())
            .map_err(AcquireError::into_transport_error)?;
        let result = backend_call(|| {
            // Read the body to its end: that is what lets the backend keep
            // the connection for the next request.
            let mut reader = lease.backend.open(&post)?;
            let mut scratch = [0u8; 4096];
            loop {
                match reader.read(&mut scratch) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                        break Err(TransportError::Timeout("prewarm read"));
                    }
                    Err(e) => break Err(TransportError::Interrupted(format!("{e:?}"))),
                }
            }
        })
        .unwrap_or_else(|failure| Err(failure.into()));
        drop(lease.backend);
        self.lanes.finish(lease.id, result.is_ok());
        // Synchronous prewarm has no FlightGuard to wake quiescence waiters.
        self.lanes.idle.notify_all();
        result.map_err(|e| self.authorization.scrub_error(e))
    }
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTransport")
            .field("provider", &self.provider)
            .field("authorization", &"<redacted>")
            .field("stats", &self.stats())
            .finish()
    }
}

impl ModelTransport for HttpTransport {
    fn route_ok(&self, provider: &str, model: &str) -> Result<(), String> {
        if provider != self.provider.name {
            return Err(TransportError::UnknownProvider {
                requested: provider.to_owned(),
                available: self.provider.name.clone(),
            }
            .to_string());
        }
        if let Some(models) = &self.provider.models
            && !models.iter().any(|rule| rule.name == model)
        {
            return Err(TransportError::ModelNotAllowed {
                model: model.to_owned(),
                provider: provider.to_owned(),
            }
            .to_string());
        }
        Ok(())
    }

    fn check_request(&self, req: &ModelRequest) -> Result<(), String> {
        dispatch_body(&self.provider, req)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.stream_dispatch(req.into(), cancel, sink);
    }

    fn supports_shared_dispatch(&self, _provider: &str, _model: &str) -> bool {
        // Built-in HTTP serializes shared URL slots directly into its body.
        true
    }

    fn sends_tools(&self, provider: &str, _model: &str) -> Option<bool> {
        // The transport owns the provider config its worker serializes with.
        (provider == self.provider.name).then_some(self.provider.send_tools)
    }

    fn check_dispatch(&self, req: &mut DispatchRequest) -> Result<(), String> {
        // dispatch_body checks route, effort, tools and output cap, not input.
        self.check_request(&req.request)
    }

    fn stream_dispatch(&self, req: DispatchRequest, cancel: CancelToken, sink: EventSink) {
        let worker = Worker {
            provider: self.provider.clone(),
            authorization: self.authorization.clone(),
            lanes: self.lanes.clone(),
            options: self.options,
            bodies: self.bodies.clone(),
        };
        let acknowledged = cancel.clone();
        let worker_sink = sink.clone();
        // Admit the worker before dispatch; the guard returns the admission on
        // every exit path (including a failed spawn or panic).
        self.lanes.counters.in_flight.fetch_add(1, Ordering::AcqRel);
        let flight = FlightGuard { lanes: self.lanes.clone() };
        let job: DispatchJob = Box::new(move || {
            let _flight = flight;
            worker.run(req, cancel, worker_sink);
        });
        if let Err(e) = TransportWorkers::submit(&self.workers.pool, job) {
            let _ = sink.send(TransportEvent::Failed {
                error: format!(
                    "transport failure: worker thread unavailable ({:?})",
                    e.kind()
                ),
            });
            acknowledged.acknowledge();
        }
        // `sink` is dropped here. The clone inside the worker keeps the stream
        // open; the stream closes when the worker is done with it.
    }
}

/// One admitted transport worker. Dropping it returns the admission and wakes
/// any diagnostic waiting for quiescence.
struct FlightGuard {
    lanes: Arc<Lanes>,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let _pool = self.lanes.lock();
        self.lanes.counters.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.lanes.idle.notify_all();
    }
}

struct Worker {
    provider: ProviderConfig,
    authorization: Secret,
    lanes: Arc<Lanes>,
    options: PumpOptions,
    bodies: Arc<EncodedBodyCache>,
}

impl Worker {
    /// Reuse the immutable encoded body only for an exactly equal certified
    /// shared-slot dispatch. Misses run the original safe typed encoder.
    fn encoded_body(&self, request: &DispatchRequest, body: &Body<'_>) -> Result<HttpBody, HttpFailure> {
        let slots = request.images.cache_key();
        if let Some(key) = slots.as_ref()
            && let Some(body) = self.bodies.lookup(&request.request, key)
        {
            return Ok(body);
        }
        let encoded = HttpBody::new(
            super::dispatch::encode(body)
                .map_err(|_| HttpFailure::other("cannot encode request"))?,
        );
        if let Some(slots) = slots {
            self.bodies.insert(request.request.clone(), slots, encoded.clone());
        }
        Ok(encoded)
    }

    // Only used for an unwind before an outcome was delivered. Cancellation
    // can win while the factory is running, before any hook has been armed.
    fn report_unwind(&self, failure: TransportError, cancel: &CancelToken, sink: &EventSink) -> StreamEnd {
        let (event, end) = if cancel.is_cancelled() {
            (TransportEvent::Cancelled, StreamEnd::Cancelled)
        } else {
            let error = self.authorization.scrub_error(failure).to_string();
            (TransportEvent::Failed { error: error.clone() }, StreamEnd::Failed(error))
        };
        if sink.send(event) { end } else { StreamEnd::Closed }
    }

    fn run(self, request: DispatchRequest, cancel: CancelToken, sink: EventSink) {
        let counters = &self.lanes.counters;
        Counters::bump(&counters.requests);
        if cancel.is_cancelled() {
            let _ = sink.send(TransportEvent::Cancelled);
            Counters::bump(&counters.cancelled);
            cancel.acknowledge();
            return;
        }
        let mut body = match dispatch_body(&self.provider, &request.request) {
            Ok(body) => body,
            Err(e) => {
                let error = self.authorization.scrub_error(e).to_string();
                let _ = sink.send(TransportEvent::Failed { error });
                Counters::bump(&counters.failed);
                cancel.acknowledge();
                return;
            }
        };
        let lease = match self.lanes.acquire(&cancel) {
            Ok(lease) => lease,
            Err(AcquireError::Cancelled) => {
                let _ = sink.send(TransportEvent::Cancelled);
                Counters::bump(&counters.cancelled);
                cancel.acknowledge();
                return;
            }
            Err(failure @ AcquireError::FactoryPanicked) => {
                counters.record_end(self.report_unwind(failure.into_transport_error(), &cancel, &sink));
                cancel.acknowledge();
                return;
            }
            Err(busy @ AcquireError::Busy { .. }) => {
                let error = busy.into_transport_error().to_string();
                let _ = sink.send(TransportEvent::Failed { error });
                Counters::bump(&counters.failed);
                cancel.acknowledge();
                return;
            }
        };
        // Serialize only after admission, then release the original request
        // before waiting for the server. Cancellation during encoding must
        // still prevent the backend from opening.
        body.input.images = Some(&request.images);
        let post = self
            .encoded_body(&request, &body)
            .map(|encoded| HttpRequest::from_encoded(&self.provider, &self.authorization, encoded));
        drop(body);
        drop(request);
        let hook = self.arm(&lease, &cancel);
        let Some(hook) = hook else {
            // Cancelled between the first check and the hook: nothing was sent.
            drop(lease.backend);
            self.lanes.finish(lease.id, true);
            let _ = sink.send(TransportEvent::Cancelled);
            Counters::bump(&counters.cancelled);
            cancel.acknowledge();
            return;
        };
        // A reader can unwind while draining *after* the terminal event.
        // Preserve that outcome, discard the lane and never send a second one.
        let mut settled = None;
        let result = backend_call(|| {
            let mut reader = post.and_then(|post| lease.backend.open(&post))?;
            if let Some(us) = lease.backend.direct_connect_us() {
                let tls = self.provider.endpoint.get(..8)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
                let _ = cancel.inner.connection.set((us, tls));
            }
            Ok::<_, HttpFailure>(pump(&mut reader, &cancel, &self.options, |event| {
                match &event {
                    TransportEvent::Completed { .. } => settled = Some(StreamEnd::Completed),
                    TransportEvent::Failed { error } => settled = Some(StreamEnd::Failed(error.clone())),
                    TransportEvent::Cancelled => settled = Some(StreamEnd::Cancelled),
                    _ => {}
                }
                let accepted = sink.send(event);
                if !accepted {
                    // Even a terminal event can be refused by a closed or
                    // bounded receiver. Preserve pump's Closed outcome.
                    settled = Some(StreamEnd::Closed);
                }
                accepted
            }))
        });
        let (end, reusable) = match result {
            Ok(Ok(report)) => {
                let reusable = report.end == StreamEnd::Completed && report.eof;
                (report.end, reusable)
            }
            Err(failure) => {
                let end = settled.unwrap_or_else(|| self.report_unwind(failure.into(), &cancel, &sink));
                (end, false)
            }
            Ok(Err(failure)) => {
                if cancel.is_cancelled() {
                    // The interrupt made the attempt fail: a cancellation,
                    // not a failure.
                    let _ = sink.send(TransportEvent::Cancelled);
                    (StreamEnd::Cancelled, false)
                } else {
                    let error = self.authorization.scrub_error(failure.into()).to_string();
                    let _ = sink.send(TransportEvent::Failed {
                        error: error.clone(),
                    });
                    (StreamEnd::Failed(error), false)
                }
            }
        };
        drop(lease.backend);
        // Take the interrupt back before the lane is handed on. A cancel
        // that already holds it is stopped by the lease generation.
        cancel.disarm(hook);
        self.lanes.finish(lease.id, reusable);
        counters.record_end(end);
        cancel.acknowledge();
    }

    /// Arms the interrupt of this request's lease. The hook re-checks, under
    /// the lane lock, that the lane is still held by that exact lease.
    fn arm(&self, lease: &Lease, cancel: &CancelToken) -> Option<u64> {
        let lanes = self.lanes.clone();
        let backend = lease.backend.clone();
        let (id, generation) = (lease.id, lease.lease);
        cancel.arm(move || {
            if lanes.interrupt_current(id, generation) {
                interrupt_backend(backend);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Idle(Arc<AtomicUsize>);

    impl HttpBackend for Idle {
        fn open(&self, _: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
            Ok(Box::new(std::io::empty()))
        }

        fn interrupt(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn test_lanes(limits: LaneLimits, interrupts: Arc<AtomicUsize>) -> Lanes {
        Lanes {
            make: Arc::new(move || Box::new(Idle(interrupts.clone())) as Box<dyn HttpBackend>),
            inner: Mutex::new(Pool {
                lanes: Vec::new(),
                waiters: HashMap::new(),
                creating: 0,
                limits,
            }),
            idle: Condvar::new(),
            next_id: AtomicU64::new(1),
            next_lease: AtomicU64::new(1),
            counters: Counters::default(),
        }
    }

    fn wait_for_lane_hook(token: &CancelToken, armed: bool) -> bool {
        let started = Instant::now();
        loop {
            if token.lock().hooks.len() == usize::from(armed) {
                return true;
            }
            if started.elapsed() >= Duration::from_secs(2) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_returned_lease_cannot_interrupt_the_next_one() {
        let interrupts = Arc::new(AtomicUsize::new(0));
        let lanes = test_lanes(LaneLimits::default(), interrupts.clone());
        let token = CancelToken::new();
        let first = lanes.acquire(&token).unwrap();
        lanes.finish(first.id, true);
        // The lane is idle and about to be handed to the next request. The
        // first request's token may still hold its interrupt at this point.
        let second = lanes.acquire(&token).unwrap();
        assert_eq!(first.id, second.id, "the lane was reused");
        assert_ne!(first.lease, second.lease);
        assert!(
            !lanes.interrupt_current(first.id, first.lease),
            "a returned lease must not interrupt the next request"
        );
        assert_eq!(interrupts.load(Ordering::SeqCst), 0);
        assert!(lanes.interrupt_current(second.id, second.lease));
    }

    #[test]
    fn a_request_waits_for_a_lane_and_gives_up_after_the_timeout() {
        let limits = LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_millis(50),
            ..LaneLimits::default()
        };
        let lanes = test_lanes(limits, Arc::new(AtomicUsize::new(0)));
        let token = CancelToken::new();
        let held = lanes.acquire(&token).unwrap();
        let started = Instant::now();
        assert_eq!(
            lanes.acquire(&token).err(),
            Some(AcquireError::Busy {
                lanes: 1,
                waited: Duration::from_millis(50)
            })
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(token.lock().hooks.is_empty(), "timeout left an interrupt armed");
        assert!(lanes.lock().waiters.is_empty());
        assert_eq!(lanes.counters.lanes_created.load(Ordering::Relaxed), 1);
        lanes.finish(held.id, true);
        assert!(lanes.acquire(&token).is_ok());
    }

    #[test]
    fn a_waiting_request_takes_the_lane_that_is_freed() {
        let limits = LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_secs(5),
            ..LaneLimits::default()
        };
        let lanes = Arc::new(test_lanes(limits, Arc::new(AtomicUsize::new(0))));
        let held = lanes.acquire(&CancelToken::new()).unwrap();
        let token = CancelToken::new();
        let waiter = {
            let lanes = lanes.clone();
            let token = token.clone();
            std::thread::spawn(move || lanes.acquire(&token))
        };
        let armed = wait_for_lane_hook(&token, true);
        lanes.finish(held.id, true);
        let lease = waiter.join().unwrap().expect("the freed lane");
        assert!(armed, "the request never armed a lane wait");
        assert!(token.lock().hooks.is_empty(), "lease inherited a wait hook");
        assert!(lanes.lock().waiters.is_empty());
        assert_eq!(lease.id, held.id);
        lanes.finish(lease.id, true);
    }

    #[test]
    fn capacity_added_after_the_wait_expired_cannot_admit_the_request() {
        let timeout = Duration::from_millis(200);
        let limits = LaneLimits {
            max_lanes: 1,
            acquire_timeout: timeout,
            ..LaneLimits::default()
        };
        let lanes = Arc::new(test_lanes(limits, Arc::new(AtomicUsize::new(0))));
        let held = lanes.acquire(&CancelToken::new()).unwrap();
        let token = CancelToken::new();
        let waiter = {
            let lanes = lanes.clone();
            let token = token.clone();
            std::thread::spawn(move || lanes.acquire(&token))
        };
        let armed = wait_for_lane_hook(&token, true);
        let mut pool = lanes.lock();
        // No capacity signal or cancellation. The wait has timed out
        // once it withdraws its hook, but cannot yet recheck the pool.
        let expired = wait_for_lane_hook(&token, false);
        pool.limits.max_lanes = 2;
        drop(pool);
        let result = waiter.join().unwrap();
        lanes.finish(held.id, true);
        assert!(armed && expired, "the test did not observe the wait expire");
        assert_eq!(
            result.err(),
            Some(AcquireError::Busy {
                lanes: 1,
                waited: timeout
            })
        );
        assert_eq!(lanes.counters.lanes_created.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_waiting_request_can_be_cancelled() {
        const LOOSE: Duration = Duration::from_secs(2);
        let limits = LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_secs(10),
            ..LaneLimits::default()
        };
        let interrupts = Arc::new(AtomicUsize::new(0));
        let lanes = Arc::new(test_lanes(limits, interrupts.clone()));
        let held = lanes.acquire(&CancelToken::new()).unwrap();
        let token = CancelToken::new();
        let (finished, result) = std::sync::mpsc::channel();
        let waiter = {
            let lanes = lanes.clone();
            let token = token.clone();
            std::thread::spawn(move || finished.send(lanes.acquire(&token).err()).unwrap())
        };
        let armed = wait_for_lane_hook(&token, true);
        // The caller can request cancellation even while another thread
        // owns the pool lock. The waiter must wake without a lane return.
        let pool = lanes.lock();
        let (sent, called) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || {
            token.cancel();
            sent.send(()).unwrap();
        });
        let returned = called.recv_timeout(LOOSE);
        drop(pool);
        caller.join().unwrap();
        let end = result.recv_timeout(LOOSE);
        lanes.finish(held.id, true);
        waiter.join().unwrap();
        assert!(armed, "the request never armed a lane wait");
        assert_eq!(returned, Ok(()), "cancel took the pool lock");
        assert_eq!(end, Ok(Some(AcquireError::Cancelled)));
        assert!(lanes.lock().waiters.is_empty());
        assert_eq!(interrupts.load(Ordering::SeqCst), 0);
        assert_eq!(lanes.counters.lanes_reused.load(Ordering::Relaxed), 0);
    }
}
#[cfg(test)]
mod body_cache_tests {
    use super::super::dispatch::ImageSlotsKey;
    use super::*;
    use crate::transport::{ImageSlots, OriginToken, PreparedImageUrl, build_body};
    use serde_json::json;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(10);
    const SSE: &[u8] = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";

    fn test_provider(endpoint: &str) -> ProviderConfig {
        ProviderConfig {
            name: "record".into(),
            endpoint: endpoint.into(),
            ..ProviderConfig::deepseek_official()
        }
    }

    fn wire(request: &ModelRequest) -> String {
        serde_json::to_string(&build_body(&test_provider("offline"), request).unwrap()).unwrap()
    }

    struct TestSource { url: String }

    struct TestPrepared { source: Arc<TestSource> }

    impl AsRef<str> for TestPrepared {
        fn as_ref(&self) -> &str { &self.source.url }
    }

    impl PreparedImageUrl for TestPrepared {
        fn prepared_origin(&self) -> OriginToken {
            let source: Arc<dyn std::any::Any + Send + Sync> = self.source.clone();
            OriginToken::new(Arc::downgrade(&source), 0)
        }
    }

    fn prepared_dispatch(
        url: &str,
        source: Arc<TestSource>,
        detail: Option<&str>,
    ) -> (DispatchRequest, ModelRequest) {
        let mut part = json!({"type":"input_image","image_url":""});
        if let Some(detail) = detail { part["detail"] = json!(detail); }
        let request = ModelRequest::new(
            "model",
            "record",
            vec![json!({"role":"user","content":[part]})],
        );
        let mut expected = request.clone();
        expected.input[0]["content"][0]["image_url"] = json!(url);
        let mut slots = ImageSlots::new(0);
        slots.push_prepared(0, url.len(), TestPrepared { source });
        (DispatchRequest::new(request, slots), expected)
    }

    fn plain_dispatch(url: &str) -> (DispatchRequest, ModelRequest) {
        let request = ModelRequest::new(
            "model",
            "record",
            vec![json!({"role":"user","content":[{"type":"input_image","image_url":""}]})],
        );
        let mut expected = request.clone();
        expected.input[0]["content"][0]["image_url"] = json!(url);
        let mut slots = ImageSlots::new(0);
        slots.push(0, url.len(), url.to_owned());
        (DispatchRequest::new(request, slots), expected)
    }

    #[derive(Clone, Default)]
    struct Capture {
        seen: Arc<Mutex<Vec<HttpRequest>>>,
        opens: Arc<AtomicUsize>,
    }

    impl HttpBackend for Capture {
        fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(req.clone());
            Ok(Box::new(std::io::Cursor::new(SSE)))
        }
        fn interrupt(&self) {}
    }

    fn capture_transport(
        endpoint: &str,
        key: &str,
    ) -> (HttpTransport, Capture) {
        let capture = Capture::default();
        let made = capture.clone();
        let http = HttpTransport::with_backend(
            test_provider(endpoint),
            key,
            Arc::new(move || Box::new(made.clone())),
        );
        (http, capture)
    }

    fn wait_seen(capture: &Capture, count: usize) {
        let deadline = Instant::now() + WAIT;
        loop {
            if capture.seen.lock().unwrap().len() >= count { return; }
            assert!(Instant::now() < deadline, "request did not reach backend");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn send(http: &HttpTransport, capture: &Capture, dispatch: DispatchRequest, count: usize) -> HttpRequest {
        let (sink, events, _, _) = EventSink::new(|| {});
        let cancel = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(http, dispatch, cancel.clone(), sink);
        wait_seen(capture, count);
        assert!(cancel.wait_acknowledged(WAIT));
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), TransportEvent::Completed { .. }));
        capture.seen.lock().unwrap()[count - 1].clone()
    }

    #[cfg(feature = "ureq")]
    #[test]
    fn reused_connection_short_content_length_is_failed_without_replay() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut requests = 0usize;
            let truncated = &SSE[..SSE.len() - 1];
            for (length, body, keep_alive) in [
                (SSE.len(), SSE, true),
                (SSE.len() + 4, truncated, false),
            ] {
                let mut content_length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse::<usize>().ok();
                    }
                }
                let mut request_body = vec![0u8; content_length.expect("content length")];
                reader.read_exact(&mut request_body).unwrap();
                assert!(request_body.starts_with(br#"{"#));
                let connection = if keep_alive { "keep-alive" } else { "close" };
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: {connection}\r\n\r\n"
                )
                .unwrap();
                reader.get_mut().write_all(body).unwrap();
                reader.get_mut().flush().unwrap();
                requests += 1;
                if !keep_alive {
                    break;
                }
            }
            requests
        });

        let provider = ProviderConfig {
            name: "record".into(),
            endpoint,
            ..ProviderConfig::deepseek_official()
        };
        let http = HttpTransport::ureq(provider, "local-key");
        let dispatch = || DispatchRequest::from(ModelRequest::text("model", "record", "ping"));

        let (sink1, events1, _, _) = EventSink::new(|| {});
        let cancel1 = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch(), cancel1.clone(), sink1);
        assert!(cancel1.wait_acknowledged(WAIT));
        let first = events1.recv_timeout(WAIT).unwrap();
        assert!(matches!(first, TransportEvent::Completed { .. }), "first response: {first:?}");
        assert!(http.wait_quiescent(WAIT));

        let (sink2, events2, _, _) = EventSink::new(|| {});
        let cancel2 = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch(), cancel2.clone(), sink2);
        assert!(cancel2.wait_acknowledged(WAIT));
        let second = events2.recv_timeout(WAIT).unwrap();
        assert!(matches!(second, TransportEvent::Failed { .. }), "truncated response: {second:?}");
        assert!(http.wait_quiescent(WAIT));
        let stats = http.stats();
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.completed, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(server.join().unwrap(), 2);
    }

    #[cfg(feature = "ureq")]
    #[test]
    fn terminal_frame_before_length_error_discards_lane_before_next_request() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut connections = 0usize;
            let plans = vec![
                vec![(SSE.len(), true), (SSE.len() + 4, false)],
                vec![(SSE.len(), true)],
            ];
            let mut requests = 0usize;
            for plan in plans {
                let (stream, _) = listener.accept().unwrap();
                connections += 1;
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                for (length, keep_alive) in plan {
                    let mut content_length = None;
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            content_length = value.trim().parse::<usize>().ok();
                        }
                    }
                    let mut request_body = vec![0u8; content_length.expect("content length")];
                    reader.read_exact(&mut request_body).unwrap();
                    assert!(request_body.starts_with(br#"{"#));
                    let connection = if keep_alive { "keep-alive" } else { "close" };
                    write!(
                        reader.get_mut(),
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: {connection}\r\n\r\n"
                    )
                    .unwrap();
                    reader.get_mut().write_all(SSE).unwrap();
                    reader.get_mut().flush().unwrap();
                    requests += 1;
                }
            }
            (connections, requests)
        });

        let provider = ProviderConfig {
            name: "record".into(),
            endpoint,
            ..ProviderConfig::deepseek_official()
        };
        let http = HttpTransport::ureq(provider, "local-key");
        let dispatch = || DispatchRequest::from(ModelRequest::text("model", "record", "ping"));

        let (sink1, events1, _, _) = EventSink::new(|| {});
        let cancel1 = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch(), cancel1.clone(), sink1);
        assert!(cancel1.wait_acknowledged(WAIT));
        assert!(matches!(
            events1.recv_timeout(WAIT).unwrap(),
            TransportEvent::Completed { .. }
        ));
        assert!(http.wait_quiescent(WAIT));
        let first = http.stats();
        assert_eq!((first.requests, first.completed, first.failed), (1, 1, 0));
        assert_eq!((first.lanes_created, first.lanes_reused, first.lanes_discarded), (1, 0, 0));

        let (sink2, events2, _, _) = EventSink::new(|| {});
        let cancel2 = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch(), cancel2.clone(), sink2);
        assert!(cancel2.wait_acknowledged(WAIT));
        assert!(matches!(
            events2.recv_timeout(WAIT).unwrap(),
            TransportEvent::Completed { .. }
        ));
        assert!(http.wait_quiescent(WAIT));
        let second = http.stats();
        assert_eq!((second.requests, second.completed, second.failed), (2, 2, 0));
        assert_eq!((second.lanes_created, second.lanes_reused, second.lanes_discarded), (1, 1, 1));

        let (sink3, events3, _, _) = EventSink::new(|| {});
        let cancel3 = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch(), cancel3.clone(), sink3);
        assert!(cancel3.wait_acknowledged(WAIT));
        assert!(matches!(
            events3.recv_timeout(WAIT).unwrap(),
            TransportEvent::Completed { .. }
        ));
        assert!(http.wait_quiescent(WAIT));
        let third = http.stats();
        assert_eq!((third.requests, third.completed, third.failed), (3, 3, 0));
        assert_eq!((third.lanes_created, third.lanes_reused, third.lanes_discarded), (2, 1, 1));
        assert_eq!(server.join().unwrap(), (2, 3));
    }

    #[test]
    fn exact_equal_certified_dispatch_reuses_one_immutable_body_and_matches_fresh_wire() {
        let (http, capture) = capture_transport("offline", "key-A");
        let url = format!("data:测试/😀,line\n\"quoted\"\\end{}", "A".repeat(4096));
        let source = Arc::new(TestSource { url: url.clone() });
        let (first, expected) = prepared_dispatch(&url, source.clone(), Some("high"));
        let first = send(&http, &capture, first, 1);
        assert_eq!(first.body.as_str(), wire(&expected));
        assert_eq!(first.authorization, "Bearer key-A");
        assert_eq!(first.url, "offline");
        assert!(!first.body.contains("key-A"), "authorization never lives in the cached body");

        let (second, expected2) = prepared_dispatch(&url, source.clone(), Some("high"));
        assert_eq!(expected, expected2);
        let second = send(&http, &capture, second, 2);
        assert_eq!(second.body, first.body);
        assert_eq!(second.body.as_str(), wire(&expected2));
        assert!(Arc::ptr_eq(&second.body.0, &first.body.0), "exact equal dispatch reuses immutable body Arc");
        assert_eq!(capture.opens.load(Ordering::SeqCst), 2, "backend still runs once per dispatch");
        assert_eq!(format!("{:?}", second.body), format!("HttpBody({})", second.body.len()));
        assert_eq!(second.body.len(), second.body.as_str().len());
        assert_eq!(second.body.as_ref(), second.body.as_str());
        assert_eq!(second.body.to_string(), second.body.as_str());
        assert_eq!(second.body.clone(), second.body);
    }

    #[test]
    fn any_request_or_dispatcher_change_misses_and_uses_fresh_encoded_body() {
        let (http, capture) = capture_transport("offline", "key-A");
        let url = "data:image/jpeg;base64,plainAAAA";
        let source = Arc::new(TestSource { url: url.to_owned() });
        let (base, base_expected) = prepared_dispatch(url, source.clone(), Some("high"));
        let first = send(&http, &capture, base, 1);
        assert_eq!(first.body.as_str(), wire(&base_expected));
        let mut previous = first.body.clone();
        let mut count = 1;

        enum Change {
            Model,
            Instructions,
            Tools,
            ToolChoice,
            Effort,
            MaxOutput,
            InputOrder,
            Detail,
            Bytes,
            NewOrigin,
        }
        for change in [
            Change::Model, Change::Instructions, Change::Tools, Change::ToolChoice,
            Change::Effort, Change::MaxOutput, Change::InputOrder, Change::Detail,
            Change::Bytes, Change::NewOrigin,
        ] {
            let (mut dispatch, mut expected) = prepared_dispatch(url, source.clone(), Some("high"));
            let label = match change {
                Change::Model => { dispatch.request.model = "model-2".into(); expected.model = "model-2".into(); "model" }
                Change::Instructions => { dispatch.request.instructions = Some("instruction changed".into()); expected.instructions = dispatch.request.instructions.clone(); "instructions" }
                Change::Tools => { let tools = Some(vec![json!({"type":"function","name":"changed"})]); dispatch.request.tools = tools.clone(); expected.tools = tools; "tools" }
                Change::ToolChoice => { dispatch.request.tool_choice = Some("auto".into()); expected.tool_choice = dispatch.request.tool_choice.clone(); "tool_choice" }
                Change::Effort => { dispatch.request.effort = Some("low".into()); expected.effort = dispatch.request.effort.clone(); "effort" }
                Change::MaxOutput => { dispatch.request.max_output = Some(128); expected.max_output = Some(128); "max_output" }
                Change::InputOrder => {
                    let tail = json!({"role":"assistant","content":[{"type":"output_text","text":"previous"}]});
                    dispatch.request.input.push(tail.clone());
                    expected.input.push(tail);
                    "input order/text"
                }
                Change::Detail => { dispatch.request.input[0]["content"][0]["detail"] = json!("low"); expected.input[0]["content"][0]["detail"] = json!("low"); "detail" }
                Change::Bytes => { dispatch.images.bytes += 1; "slot bytes" }
                Change::NewOrigin => {
                    let other = Arc::new(TestSource { url: url.to_owned() });
                    let (mut d2, _) = prepared_dispatch(url, other, Some("high"));
                    d2.request = dispatch.request.clone();
                    dispatch = d2;
                    "different immutable origin block with equal URL"
                }
            };
            let request = send(&http, &capture, dispatch, count + 1);
            count += 1;
            assert_eq!(request.body.as_str(), wire(&expected), "{label} must encode exact changed bytes");
            assert!(!Arc::ptr_eq(&request.body.0, &previous.0), "{label} must miss and return a fresh owned body");
            previous = request.body.clone();
        }
    }

    #[test]
    fn stale_or_reallocated_origin_never_hits_and_cache_does_not_prolong_images() {
        let (http, capture) = capture_transport("offline", "key-A");
        let url = "data:image/jpeg;base64,staleAAAA";
        let old_body;
        let weak;
        {
            let source = Arc::new(TestSource { url: url.to_owned() });
            weak = Arc::downgrade(&source);
            let (dispatch, expected) = prepared_dispatch(url, source.clone(), Some("high"));
            let req = send(&http, &capture, dispatch, 1);
            assert_eq!(req.body.as_str(), wire(&expected));
            old_body = req.body.clone();
            assert_eq!(Arc::strong_count(&source), 1, "only the live source remains; cache holds Weak");
        }
        assert!(weak.upgrade().is_none(), "cache/request key must not keep the prepared image block alive");
        // A new block may even get the same allocator address; old Weak is dead.
        let new_source = Arc::new(TestSource { url: url.to_owned() });
        let (dispatch2, expected2) = prepared_dispatch(url, new_source.clone(), Some("high"));
        let req2 = send(&http, &capture, dispatch2, 2);
        assert_eq!(req2.body.as_str(), wire(&expected2));
        assert!(!Arc::ptr_eq(&req2.body.0, &old_body.0), "stale/reallocated origin must miss fresh");
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn no_image_plain_and_mixed_uncertified_slots_keep_fresh_paths() {
        let (http, capture) = capture_transport("offline", "key-A");
        let url = "data:image/jpeg;base64,plainAAAA";
        let mut count = 0;
        // Plain (uncertified) shared slot: never cached even with equal values.
        let (plain1, expected1) = plain_dispatch(url);
        let req1 = send(&http, &capture, plain1, { count += 1; count });
        assert_eq!(req1.body.as_str(), wire(&expected1));
        let (plain2, expected2) = plain_dispatch(url);
        let req2 = send(&http, &capture, plain2, { count += 1; count });
        assert_eq!(req2.body.as_str(), wire(&expected2));
        assert!(!Arc::ptr_eq(&req1.body.0, &req2.body.0), "uncertified plain slot must encode fresh");
        // Mixed certified + plain: cache key is None, both dispatches fresh.
        let source = Arc::new(TestSource { url: url.to_owned() });
        let make_mixed = || {
            let content = vec![
                json!({"type":"input_image","image_url":"","detail":"high"}),
                json!({"type":"input_image","image_url":"","detail":"low"}),
                json!({"type":"input_text","text":"tail"}),
            ];
            let request = ModelRequest::new("model", "record", vec![json!({"role":"user","content":content})]);
            let mut expected = request.clone();
            expected.input[0]["content"][0]["image_url"] = json!(url);
            expected.input[0]["content"][1]["image_url"] = json!("data:image/png;base64,literalAAA");
            let mut slots = ImageSlots::new(0);
            slots.push_prepared(0, url.len(), TestPrepared { source: source.clone() });
            slots.push(1, 31, "data:image/png;base64,literalAAA".to_owned());
            (DispatchRequest::new(request, slots), expected)
        };
        let (m1, me1) = make_mixed();
        let mr1 = send(&http, &capture, m1, { count += 1; count });
        assert_eq!(mr1.body.as_str(), wire(&me1));
        let (m2, me2) = make_mixed();
        let mr2 = send(&http, &capture, m2, { count += 1; count });
        assert_eq!(mr2.body.as_str(), wire(&me2));
        assert!(!Arc::ptr_eq(&mr1.body.0, &mr2.body.0), "mixed uncertified slots must miss fresh");
        // No-image (ordinary owned ModelRequest) path unchanged and fresh.
        let request = ModelRequest::new("model", "record", vec![json!({"role":"user","content":[{"type":"input_text","text":"no images"}]})]);
        let r1 = send(&http, &capture, DispatchRequest::from(request.clone()), { count += 1; count });
        assert_eq!(r1.body.as_str(), wire(&request));
        let r2 = send(&http, &capture, DispatchRequest::from(request.clone()), { count += 1; count });
        assert_eq!(r2.body.as_str(), wire(&request));
        assert!(!Arc::ptr_eq(&r1.body.0, &r2.body.0), "no-images path remains fresh ordinary serde encode");
    }

    #[test]
    fn cloned_transport_shares_cache_but_authorization_and_endpoint_are_fresh_per_instance() {
        let url = "data:image/jpeg;base64,sharedAAAA";
        let source = Arc::new(TestSource { url: url.to_owned() });
        let (a, cap_a) = capture_transport("https://a.invalid/", "key-A");
        let (d1, expected) = prepared_dispatch(url, source.clone(), Some("high"));
        let first = send(&a, &cap_a, d1, 1);
        let (d2, _) = prepared_dispatch(url, source.clone(), Some("high"));
        let cloned = a.clone();
        let second = send(&cloned, &cap_a, d2, 2);
        assert_eq!(second.body, first.body);
        assert!(Arc::ptr_eq(&first.body.0, &second.body.0), "clones share the bounded body cache");
        assert_eq!(first.authorization, "Bearer key-A");
        assert_eq!(first.url, "https://a.invalid/");
        assert!(!first.body.contains("key-A"));
        assert_eq!(first.body.as_str(), wire(&expected));

        let (b, cap_b) = capture_transport("https://b.invalid/", "key-B");
        let (d3, _) = prepared_dispatch(url, source.clone(), Some("high"));
        let other = send(&b, &cap_b, d3, 1);
        assert_eq!(other.body, first.body, "identical request payload bytes");
        assert!(!Arc::ptr_eq(&other.body.0, &first.body.0), "cache is per transport instance");
        assert_eq!(other.authorization, "Bearer key-B");
        assert_eq!(other.url, "https://b.invalid/");
        assert!(!other.body.contains("key-B"));
    }

    #[test]
    fn concurrent_equal_and_different_certified_dispatches_never_cross_contaminate() {
        let (http, capture) = capture_transport("offline", "key-A");
        let url_a = "data:image/jpeg;base64,concurrentAAAA";
        let url_b = "data:image/jpeg;base64,otherBBBB";
        let source_a = Arc::new(TestSource { url: url_a.to_owned() });
        let source_b = Arc::new(TestSource { url: url_b.to_owned() });
        let expected_a_outer = wire(&prepared_dispatch(url_a, source_a.clone(), Some("high")).1);
        let expected_a = expected_a_outer.clone();
        let expected_b_outer = wire(&prepared_dispatch(url_b, source_b.clone(), Some("high")).1);
        let expected_b = expected_b_outer.clone();
        let http_a = http.clone();
        let http_b = http.clone();
        let seen_a = capture.seen.clone();
        let seen_b = capture.seen.clone();
        let sa = source_a.clone();
        let sb = source_b.clone();
        let ta = std::thread::spawn(move || -> (HttpRequest, TransportEvent) {
            let (dispatch, _) = prepared_dispatch(url_a, sa, Some("high"));
            let (sink, events, _, _) = EventSink::new(|| {});
            let cancel = CancelToken::new();
            <HttpTransport as ModelTransport>::stream_dispatch(&http_a, dispatch, cancel.clone(), sink);
            assert!(cancel.wait_acknowledged(WAIT));
            let req = seen_a.lock().unwrap().iter().find(|r| r.body.as_str() == expected_a).cloned().expect("A reached backend");
            (req, events.recv_timeout(WAIT).unwrap())
        });
        let tb = std::thread::spawn(move || -> (HttpRequest, TransportEvent) {
            let (dispatch, _) = prepared_dispatch(url_b, sb, Some("high"));
            let (sink, events, _, _) = EventSink::new(|| {});
            let cancel = CancelToken::new();
            <HttpTransport as ModelTransport>::stream_dispatch(&http_b, dispatch, cancel.clone(), sink);
            assert!(cancel.wait_acknowledged(WAIT));
            let req = seen_b.lock().unwrap().iter().find(|r| r.body.as_str() == expected_b).cloned().expect("B reached backend");
            (req, events.recv_timeout(WAIT).unwrap())
        });
        let (ra, ea) = ta.join().unwrap();
        let (rb, eb) = tb.join().unwrap();
        assert!(matches!(ea, TransportEvent::Completed { .. }));
        assert!(matches!(eb, TransportEvent::Completed { .. }));
        assert_eq!(ra.body.as_str(), expected_a_outer);
        assert_eq!(rb.body.as_str(), expected_b_outer);
        assert_ne!(ra.body, rb.body);
        assert_eq!(capture.seen.lock().unwrap().len(), 2);
        assert_eq!(capture.opens.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn http_body_read_api_clone_eq_debug_len_and_borrowing_backends_work() {
        let body = HttpBody::from("{\"a\":1}".to_owned());
        let clone = body.clone();
        assert_eq!(body, clone);
        assert_eq!(body.as_str(), "{\"a\":1}");
        assert_eq!(&*body, "{\"a\":1}");
        assert_eq!(body.as_ref(), "{\"a\":1}");
        assert_eq!(body.len(), 7);
        assert!(!body.is_empty());
        assert!(format!("{body:?}").contains("HttpBody"));
        assert!(format!("{body:?}").contains('7'));
        let request = HttpRequest { url: "offline".into(), authorization: "secret-token".into(), accept: Some("text/event-stream".into()), body };
        let debug = format!("{request:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret-token"));
        assert!(!debug.contains("\\\"a\\\""));
        assert!(serde_json::from_str::<serde_json::Value>(&request.body).is_ok());
        assert_eq!(request.clone(), request);
        // ureq/backend-facing read APIs use &str without moving the shared body.
        assert!(request.body.as_str().starts_with('{'));
    }

    #[test]
    fn encoded_body_cache_rejects_one_body_over_the_byte_budget() {
        let cache = EncodedBodyCache::new();
        let request = ModelRequest::new(
            "model",
            "record",
            vec![json!({"role":"user","content":"payload"})],
        );
        let key = ImageSlotsKey {
            message: 0,
            bytes: 0,
            slots: Vec::new(),
        };
        cache.insert(
            request.clone(),
            key.clone(),
            HttpBody::from("x".repeat(ENCODED_BODY_CACHE_MAX_BYTES + 1)),
        );
        assert!(cache.lookup(&request, &key).is_none());
        assert_eq!(cache.inserts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn encoded_body_cache_diagnostics_count_hits_misses_inserts_and_evictions() {
        let (http, capture) = capture_transport("offline", "key-A");
        assert!(http.quiescent(), "a fresh transport has no admitted worker");
        let url = "data:image/jpeg;base64,statsAAAA";
        let source = Arc::new(TestSource { url: url.to_owned() });
        let (first, _) = prepared_dispatch(url, source.clone(), Some("high"));
        let _ = send(&http, &capture, first, 1);
        assert!(http.wait_quiescent(WAIT));
        let s = http.stats();
        assert_eq!(
            (s.cache_hits, s.cache_misses, s.cache_inserts, s.cache_evictions),
            (0, 1, 1, 0),
            "first certified dispatch is a miss and inserts its encoded body"
        );
        assert_eq!((s.in_flight, s.lanes_busy), (0, 0));

        let (second, _) = prepared_dispatch(url, source.clone(), Some("high"));
        let _ = send(&http, &capture, second, 2);
        assert!(http.wait_quiescent(WAIT));
        let s = http.stats();
        assert_eq!(
            (s.cache_hits, s.cache_misses, s.cache_inserts, s.cache_evictions),
            (1, 1, 1, 0),
            "an equal certified dispatch reuses the cached immutable body"
        );

        let other = Arc::new(TestSource { url: url.to_owned() });
        let (fresh, _) = prepared_dispatch(url, other, Some("high"));
        let _ = send(&http, &capture, fresh, 3);
        assert!(http.wait_quiescent(WAIT));
        let s = http.stats();
        assert_eq!(
            (s.cache_hits, s.cache_misses, s.cache_inserts, s.cache_evictions),
            (1, 2, 2, 0),
            "a second immutable origin misses and remains in the recent cache"
        );

        // More than one model/image origin can alternate without immediately
        // evicting every prior body. The ninth unique origin crosses the
        // bounded recent-set limit and evicts exactly the oldest entry.
        let mut sources = Vec::new();
        for index in 0..8 {
            let source = Arc::new(TestSource {
                url: format!("{url}-{index}"),
            });
            let (dispatch, _) = prepared_dispatch(url, source.clone(), Some("high"));
            sources.push(source);
            let _ = send(&http, &capture, dispatch, index + 4);
        }
        let s = http.stats();
        assert_eq!(
            (
                s.cache_hits,
                s.cache_misses,
                s.cache_inserts,
                s.cache_evictions
            ),
            (1, 10, 10, 2),
            "the bounded recent cache evicts only after its configured limit"
        );

        let (plain, _) = plain_dispatch(url);
        let _ = send(&http, &capture, plain, 12);
        assert!(http.wait_quiescent(WAIT));
        let s = http.stats();
        assert_eq!(
            (
                s.cache_hits,
                s.cache_misses,
                s.cache_inserts,
                s.cache_evictions
            ),
            (1, 10, 10, 2),
            "uncertified plain requests never enter the encoded-body cache"
        );
    }

    struct GateBackend {
        entered: std::sync::mpsc::SyncSender<()>,
        release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl HttpBackend for GateBackend {
        fn open(&self, _: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
            self.entered.send(()).unwrap();
            let _ = self
                .release
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv_timeout(WAIT);
            Ok(Box::new(std::io::Cursor::new(SSE)))
        }
        fn interrupt(&self) {}
    }

    #[test]
    fn quiescent_wait_observes_an_admitted_worker_and_wakes_when_it_returns() {
        use std::sync::mpsc;
        let (entered_tx, entered_rx) = mpsc::sync_channel(4);
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let http = HttpTransport::with_backend(
            test_provider("gated"),
            "key-A",
            Arc::new(move || {
                Box::new(GateBackend {
                    entered: entered_tx.clone(),
                    release: Arc::clone(&release_rx),
                })
            }),
        );
        let url = "data:image/jpeg;base64,gatedAAAA";
        let source = Arc::new(TestSource { url: url.to_owned() });
        let (dispatch, _) = prepared_dispatch(url, source, Some("high"));
        let (sink, events, _, _) = EventSink::new(|| {});
        let cancel = CancelToken::new();
        <HttpTransport as ModelTransport>::stream_dispatch(&http, dispatch, cancel.clone(), sink);
        entered_rx.recv_timeout(WAIT).expect("worker reached the backend");
        let s = http.stats();
        assert_eq!((s.in_flight, s.lanes_busy), (1, 1), "admitted worker owns a busy lane");
        assert!(!http.quiescent());
        assert!(!http.wait_quiescent(Duration::from_millis(20)));
        assert_eq!(http.stats().in_flight, 1);
        release_tx.send(()).unwrap();
        assert!(cancel.wait_acknowledged(WAIT));
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), TransportEvent::Completed { .. }));
        assert!(http.wait_quiescent(WAIT), "worker exit returns its admission and lane");
        assert!(http.quiescent());
        let s = http.stats();
        assert_eq!((s.in_flight, s.lanes_busy, s.completed), (0, 0, 1));
    }

    #[test]
    fn resident_workers_reuse_threads_across_sequential_dispatches() {
        let seen_threads = Arc::new(Mutex::new(Vec::<thread::ThreadId>::new()));
        let seen_in_backend = Arc::clone(&seen_threads);
        struct ThreadRecordingBackend(Arc<Mutex<Vec<thread::ThreadId>>>);
        impl HttpBackend for ThreadRecordingBackend {
            fn open(&self, _: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
                self.0.lock().unwrap().push(thread::current().id());
                Ok(Box::new(std::io::Cursor::new(SSE)))
            }
            fn interrupt(&self) {}
        }
        let http = HttpTransport::with_backend(
            test_provider("reuse"),
            "key-R",
            Arc::new(move || Box::new(ThreadRecordingBackend(Arc::clone(&seen_in_backend)))),
        );
        for _ in 0..8 {
            let (plain, _) = plain_dispatch("data:image/jpeg;base64,reuse");
            let (sink, events, _, _) = EventSink::new(|| {});
            let cancel = CancelToken::new();
            <HttpTransport as ModelTransport>::stream_dispatch(&http, plain, cancel.clone(), sink);
            assert!(cancel.wait_acknowledged(WAIT));
            assert!(matches!(
                events.recv_timeout(WAIT).unwrap(),
                TransportEvent::Completed { .. }
            ));
            assert!(http.wait_quiescent(WAIT));
            // Wait briefly if needed until the worker enters idle_waiting.
            let start = Instant::now();
            while http.workers.pool.state.lock().unwrap().idle_waiting == 0
                && start.elapsed() < WAIT
            {
                thread::yield_now();
            }
        }
        let ids = seen_threads.lock().unwrap();
        assert_eq!(ids.len(), 8);
        assert!(
            ids.iter().all(|id| *id == ids[0]),
            "sequential dispatches should reuse the same resident worker thread: {ids:?}"
        );
        let pool_threads = http.workers.pool.threads.lock().unwrap().len();
        assert_eq!(pool_threads, 1);
    }

    #[test]
    fn concurrent_dispatches_scale_workers_and_clone_drop_joins_cleanly() {
        use std::sync::mpsc;
        let (entered_tx, entered_rx) = mpsc::sync_channel(4);
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let http = HttpTransport::with_backend(
            test_provider("concurrent-pool"),
            "key-C",
            Arc::new(move || {
                Box::new(GateBackend {
                    entered: entered_tx.clone(),
                    release: Arc::clone(&release_rx),
                })
            }),
        );
        let clone_http = http.clone();
        let pool_ref = Arc::clone(&http.workers.pool);

        let (d1, _) = plain_dispatch("data:image/jpeg;base64,c1");
        let (d2, _) = plain_dispatch("data:image/jpeg;base64,c2");
        let (s1, e1, _, _) = EventSink::new(|| {});
        let (s2, e2, _, _) = EventSink::new(|| {});
        let c1 = CancelToken::new();
        let c2 = CancelToken::new();

        <HttpTransport as ModelTransport>::stream_dispatch(&http, d1, c1.clone(), s1);
        entered_rx.recv_timeout(WAIT).expect("first worker enters backend");
        <HttpTransport as ModelTransport>::stream_dispatch(&clone_http, d2, c2.clone(), s2);
        entered_rx
            .recv_timeout(WAIT)
            .expect("second concurrent worker must not queue behind busy first worker");

        assert_eq!(pool_ref.threads.lock().unwrap().len(), 2);
        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        assert!(c1.wait_acknowledged(WAIT) && c2.wait_acknowledged(WAIT));
        assert!(matches!(e1.recv_timeout(WAIT).unwrap(), TransportEvent::Completed { .. }));
        assert!(matches!(e2.recv_timeout(WAIT).unwrap(), TransportEvent::Completed { .. }));
        assert!(http.wait_quiescent(WAIT));

        drop(http);
        assert!(!pool_ref.state.lock().unwrap().closed, "clone still holds pool open");
        drop(clone_http);
        let state = pool_ref.state.lock().unwrap();
        assert!(state.closed, "dropping last clone closes resident worker pool");
        assert_eq!(state.active_jobs, 0);
        assert!(pool_ref.threads.lock().unwrap().is_empty(), "handles joined on last drop");
    }
}

