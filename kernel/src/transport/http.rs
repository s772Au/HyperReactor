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
    fmt,
    io::{ErrorKind, Read},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_DETAIL_CHARS: usize = 200;
const WAIT_SLICE: Duration = Duration::from_millis(5);

/// One POST to the Responses endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    /// Complete `Authorization` header value.
    pub authorization: String,
    pub accept: Option<String>,
    /// JSON request body.
    pub body: String,
}

impl HttpRequest {
    fn encode(
        provider: &ProviderConfig,
        authorization: &Secret,
        body: Body<'_>,
    ) -> Result<Self, HttpFailure> {
        Ok(Self {
            url: provider.endpoint.clone(),
            authorization: authorization.expose().to_owned(),
            accept: provider
                .accept_event_stream
                .then(|| "text/event-stream".to_owned()),
            body: super::dispatch::encode(&body)
                .map_err(|_| HttpFailure::other("cannot encode request"))?,
        })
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
}

impl Counters {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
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
    Busy { lanes: usize, waited: Duration },
}

impl AcquireError {
    fn into_transport_error(self) -> TransportError {
        match self {
            Self::Cancelled => TransportError::Backend("cancelled while waiting for a lane".into()),
            Self::Busy { lanes, waited } => TransportError::Busy {
                lanes,
                waited_ms: waited.as_millis() as u64,
            },
        }
    }
}

struct Pool {
    lanes: Vec<Lane>,
    limits: LaneLimits,
}

struct Lanes {
    make: BackendFactory,
    inner: Mutex<Pool>,
    freed: Condvar,
    next_id: AtomicU64,
    next_lease: AtomicU64,
    counters: Counters,
}

impl Lanes {
    fn lock(&self) -> MutexGuard<'_, Pool> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leases the most recently used idle lane, or a new one. When every
    /// lane is busy and the pool is full, waits for a lane to be freed
    /// until `acquire_timeout` runs out.
    fn acquire(&self, cancel: &CancelToken) -> Result<Lease, AcquireError> {
        let deadline = Instant::now()
            .checked_add(self.limits_acquire_timeout())
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        let mut pool = self.lock();
        loop {
            let idle = pool
                .lanes
                .iter()
                .enumerate()
                .filter(|(_, lane)| !lane.busy)
                .max_by_key(|(_, lane)| lane.last_used)
                .map(|(index, _)| index);
            let index = match idle {
                Some(index) => {
                    Counters::bump(&self.counters.lanes_reused);
                    index
                }
                None if pool.lanes.len() < pool.limits.max_lanes.max(1) => {
                    let backend: Arc<dyn HttpBackend> = Arc::from((self.make)());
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
                None => {
                    if cancel.is_cancelled() {
                        return Err(AcquireError::Cancelled);
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(AcquireError::Busy {
                            lanes: pool.lanes.len(),
                            waited: pool.limits.acquire_timeout,
                        });
                    }
                    pool = self
                        .freed
                        .wait_timeout(pool, (deadline - now).min(WAIT_SLICE))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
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

    fn limits_acquire_timeout(&self) -> Duration {
        self.lock().limits.acquire_timeout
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
        }
        self.freed.notify_all();
        for lane in discard {
            Counters::bump(&self.counters.lanes_discarded);
            lane.backend.interrupt();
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
                    limits: LaneLimits::default(),
                }),
                freed: Condvar::new(),
                next_id: AtomicU64::new(1),
                next_lease: AtomicU64::new(1),
                counters: Counters::default(),
            }),
            options: PumpOptions::default(),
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

    /// Replaces the lane bounds. Takes effect for the next acquisition.
    pub fn with_lane_limits(self, limits: LaneLimits) -> Self {
        self.lanes.lock().limits = limits;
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
        TransportStats {
            requests: c.requests.load(Ordering::Relaxed),
            completed: c.completed.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
            cancelled: c.cancelled.load(Ordering::Relaxed),
            lanes_created: c.lanes_created.load(Ordering::Relaxed),
            lanes_reused: c.lanes_reused.load(Ordering::Relaxed),
            lanes_discarded: c.lanes_discarded.load(Ordering::Relaxed),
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
        let result = match lease.backend.open(&post) {
            // Read the body to its end: that is what lets the backend keep
            // the connection for the next request.
            Ok(mut reader) => {
                let mut scratch = [0u8; 4096];
                loop {
                    match reader.read(&mut scratch) {
                        Ok(0) => break Ok(()),
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(e)
                            if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                        {
                            break Err(TransportError::Timeout("prewarm read"));
                        }
                        Err(e) => break Err(TransportError::Interrupted(format!("{e:?}"))),
                    }
                }
            }
            Err(failure) => Err(failure.into()),
        };
        drop(lease.backend);
        self.lanes.finish(lease.id, result.is_ok());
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
        };
        let acknowledged = cancel.clone();
        let worker_sink = sink.clone();
        let spawned = std::thread::Builder::new()
            .name("hr-transport".into())
            .spawn(move || worker.run(req, cancel, worker_sink));
        if let Err(e) = spawned {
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

struct Worker {
    provider: ProviderConfig,
    authorization: Secret,
    lanes: Arc<Lanes>,
    options: PumpOptions,
}

impl Worker {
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
        let post = HttpRequest::encode(&self.provider, &self.authorization, body);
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
        let (end, reusable) = match post.and_then(|post| lease.backend.open(&post)) {
            Ok(mut reader) => {
                if let Some(us) = lease.backend.direct_connect_us() {
                    let tls = self.provider.endpoint.get(..8)
                        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
                    let _ = cancel.inner.connection.set((us, tls));
                }
                let report = pump(&mut reader, &cancel, &self.options, |event| {
                    sink.send(event)
                });
                drop(reader);
                let reusable = report.end == StreamEnd::Completed && report.eof;
                (report.end, reusable)
            }
            Err(failure) => {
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
        match &end {
            StreamEnd::Completed => Counters::bump(&counters.completed),
            StreamEnd::Failed(_) => Counters::bump(&counters.failed),
            StreamEnd::Cancelled => Counters::bump(&counters.cancelled),
            StreamEnd::Closed => {}
        }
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
                backend.interrupt();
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
                limits,
            }),
            freed: Condvar::new(),
            next_id: AtomicU64::new(1),
            next_lease: AtomicU64::new(1),
            counters: Counters::default(),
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
        let waiter = {
            let lanes = lanes.clone();
            std::thread::spawn(move || lanes.acquire(&CancelToken::new()))
        };
        std::thread::sleep(Duration::from_millis(20));
        lanes.finish(held.id, true);
        let lease = waiter.join().unwrap().expect("the freed lane");
        assert_eq!(lease.id, held.id);
    }

    #[test]
    fn a_waiting_request_can_be_cancelled() {
        let limits = LaneLimits {
            max_lanes: 1,
            acquire_timeout: Duration::from_secs(5),
            ..LaneLimits::default()
        };
        let lanes = Arc::new(test_lanes(limits, Arc::new(AtomicUsize::new(0))));
        let _held = lanes.acquire(&CancelToken::new()).unwrap();
        let token = CancelToken::new();
        let waiter = {
            let lanes = lanes.clone();
            let token = token.clone();
            std::thread::spawn(move || lanes.acquire(&token))
        };
        std::thread::sleep(Duration::from_millis(20));
        token.cancel();
        assert_eq!(waiter.join().unwrap().err(), Some(AcquireError::Cancelled));
    }
}
