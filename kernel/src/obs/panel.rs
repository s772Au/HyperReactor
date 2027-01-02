//! Local panel server: a minimal HTTP/1.1 service on the loopback interface.
//!
//! The server exposes exactly four routes — `GET /`, `GET /summary`,
//! `GET /events?since=N` and `POST /estop` — and touches no file, no model
//! and no device. It never reads the filesystem, so directory traversal is
//! impossible by construction; paths carrying a `..` segment are rejected
//! explicitly so the behaviour is observable in tests.
//!
//! See `docs/OBSERVABILITY.md` for the wire format and the emergency stop
//! semantics.

use super::bus::EventBus;
use super::event::ObsEvent;
use super::projection::{Projection, Summary};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Port used by the panel when the host does not choose one.
pub const DEFAULT_PANEL_PORT: u16 = 17391;

const MAX_CONNECTIONS: usize = 16;
/// Emergency stops never compete with ordinary requests for a slot.
const MAX_CONTROL_CONNECTIONS: usize = 4;
const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Bounded post-response discard budget. It must comfortably cover a body just
/// over `MAX_BODY_BYTES` (the early 413 path has not consumed the body yet), or
/// closing with unread input resets the loopback connection on Windows and
/// can discard the already-written response. The loop is still bounded per
/// connection and stops once the client closes.
const MAX_DRAIN_BYTES: usize = 256 * 1024;
const MAX_HEADERS: usize = 64;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Wall clock budget of one connection, drip-fed requests included.
const CONNECTION_DEADLINE: Duration = Duration::from_secs(10);
/// How long the server keeps reading after answering, so the client sees the
/// response instead of a connection reset.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Pool refusals are answered off the accept loop in the bounded slow lane;
/// keep their drain short so a client that will not close cannot delay
/// accepting a later emergency-stop request. Worker-served early rejections
/// use the full `drain_timeout` instead.
const REFUSAL_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
/// How long a connection that sent nothing yet may take to show whether it is
/// an emergency stop, before the ordinary pool is asked to refuse it. This
/// wait runs off the accept loop.
const CLASSIFY_TIMEOUT: Duration = Duration::from_millis(250);
/// How long an emergency stop waits for a control slot before it is refused.
const CONTROL_WAIT: Duration = Duration::from_millis(250);
/// Bounded off-accept-loop classification/refusal/control-wait workers. Silent
/// or trickling clients can occupy at most this many, never the accept loop.
const MAX_SLOW_HANDLERS: usize = 8;

/// Page served for `GET /`; kept in sync with `browser/panel.html` by
/// construction, because it is the very same file.
const PANEL_PAGE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../browser/panel.html"
));

/// `data` fields the projection reads. Events sent without `raw=1` carry only
/// these, so model output and page text never reach the page by default.
const EVENT_DATA_FIELDS: [&str; 46] = [
    "action",
    "actor",
    "branch",
    "call_id",
    "captured_us",
    "cascaded",
    "changes",
    "config_version",
    "count",
    "deadline_us",
    "effect_id",
    "error",
    "feed",
    "frame_id",
    "frame_ids",
    "from",
    "function",
    "holder",
    "instance",
    "invocation",
    "level",
    "next_due_us",
    "op",
    "origin",
    "outcome",
    "parent_round",
    "path",
    "program",
    "reason",
    "root_round",
    "run_id",
    "scope",
    "source",
    "status",
    "step",
    "step_ticket",
    "stream",
    "target",
    "ticket",
    "to",
    "verb",
    "version",
    "via",
    "wait_us",
    "waited_ms",
    "waited_us",
];

/// Host callback invoked once per accepted `POST /estop`.
pub type EstopHandler = Arc<dyn Fn(EstopRequest) + Send + Sync>;

/// What the panel asks the host to stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EstopRequest {
    /// Free text from the panel, at most 256 characters.
    pub reason: String,
    /// Always `panel`.
    pub source: String,
    /// Loopback address the request came from.
    pub remote: SocketAddr,
}

/// Construction options of a panel server.
#[derive(Clone)]
pub struct PanelServerConfig {
    /// Address to bind; must be a loopback address.
    pub addr: SocketAddr,
    /// Page returned for `GET /`.
    pub page: Arc<str>,
    /// Projection shared with the host; a private one is created when absent.
    pub projection: Option<Arc<Mutex<Projection>>>,
    /// Concurrent ordinary requests served before answering `503`.
    pub max_connections: usize,
    /// Concurrent emergency stops served before answering `503`.
    pub max_control_connections: usize,
    /// Wall clock budget of one connection, drip-fed requests included.
    pub connection_deadline: Duration,
    /// How long the server keeps reading after answering, so the client sees
    /// the response instead of a connection reset.
    pub drain_timeout: Duration,
}

impl Default for PanelServerConfig {
    fn default() -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PANEL_PORT)),
            page: Arc::from(PANEL_PAGE),
            projection: None,
            max_connections: MAX_CONNECTIONS,
            max_control_connections: MAX_CONTROL_CONNECTIONS,
            connection_deadline: CONNECTION_DEADLINE,
            drain_timeout: DRAIN_TIMEOUT,
        }
    }
}

impl std::fmt::Debug for PanelServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelServerConfig")
            .field("addr", &self.addr)
            .field("page_bytes", &self.page.len())
            .field("shared_projection", &self.projection.is_some())
            .field("max_connections", &self.max_connections)
            .field("max_control_connections", &self.max_control_connections)
            .field("connection_deadline", &self.connection_deadline)
            .field("drain_timeout", &self.drain_timeout)
            .finish()
    }
}

struct Context {
    bus: EventBus,
    projection: Arc<Mutex<Projection>>,
    page: Arc<str>,
    estop: EstopHandler,
    port: u16,
    listen_ip: IpAddr,
    max_connections: usize,
    max_control_connections: usize,
    connection_deadline: Duration,
    drain_timeout: Duration,
    /// Ordinary connections in flight.
    active: Arc<AtomicUsize>,
    /// Emergency stops in flight, counted apart from the ordinary ones.
    control_active: Arc<AtomicUsize>,
    /// Pool-full work running off the accept loop (bounded small lane).
    slow_active: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

/// One line read from the request, bounded before it is buffered.
enum Line {
    Eof,
    Ready,
    TooLong,
}

/// Fold every event the bus retained after the projection's cursor.
fn fold(bus: &EventBus, projection: &mut Projection) {
    let mut subscription = bus.subscribe_since(projection.seq());
    let batch = subscription.poll();
    for event in &batch {
        projection.apply(event);
    }
    let lagged = subscription.lagged();
    if lagged > 0 {
        projection.note_gap(lagged);
    }
}

/// Local HTTP service for the observation panel.
pub struct PanelServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    bus: EventBus,
    projection: Arc<Mutex<Projection>>,
}

impl PanelServer {
    /// Bind `127.0.0.1:port` (port 0 picks a free one).
    pub fn bind(bus: EventBus, port: u16, estop: EstopHandler) -> std::io::Result<Self> {
        Self::bind_addr(bus, SocketAddr::from((Ipv4Addr::LOCALHOST, port)), estop)
    }

    /// Bind an explicit address; non-loopback addresses are refused.
    pub fn bind_addr(
        bus: EventBus,
        addr: SocketAddr,
        estop: EstopHandler,
    ) -> std::io::Result<Self> {
        Self::bind_with(
            bus,
            PanelServerConfig {
                addr,
                ..PanelServerConfig::default()
            },
            estop,
        )
    }

    /// Bind with explicit options; non-loopback addresses are refused.
    pub fn bind_with(
        bus: EventBus,
        config: PanelServerConfig,
        estop: EstopHandler,
    ) -> std::io::Result<Self> {
        if !config.addr.ip().is_loopback() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "panel server binds loopback addresses only",
            ));
        }
        let listener = TcpListener::bind(config.addr)?;
        let addr = listener.local_addr()?;
        let projection = config
            .projection
            .unwrap_or_else(|| Arc::new(Mutex::new(Projection::new())));
        let stop = Arc::new(AtomicBool::new(false));
        let context = Arc::new(Context {
            bus: bus.clone(),
            projection: projection.clone(),
            page: config.page,
            estop,
            port: addr.port(),
            listen_ip: addr.ip(),
            max_connections: config.max_connections.max(1),
            max_control_connections: config.max_control_connections.max(1),
            connection_deadline: config.connection_deadline,
            drain_timeout: config.drain_timeout,
            active: Arc::new(AtomicUsize::new(0)),
            control_active: Arc::new(AtomicUsize::new(0)),
            slow_active: Arc::new(AtomicUsize::new(0)),
            stop: stop.clone(),
        });
        let accept = std::thread::Builder::new()
            .name("obs-panel".to_string())
            .spawn(move || accept_loop(listener, context))?;
        Ok(Self {
            addr,
            stop,
            accept: Some(accept),
            bus,
            projection,
        })
    }

    /// Address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// URL the panel page is served from, using the actual bound address.
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Projection backing `GET /summary`.
    pub fn projection(&self) -> Arc<Mutex<Projection>> {
        self.projection.clone()
    }

    /// Fold pending events and return the current summary.
    pub fn summary(&self) -> Summary {
        let mut projection = self
            .projection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        fold(&self.bus, &mut projection);
        projection.summary_with_dropped(self.bus.dropped())
    }

    /// Stop accepting connections and wait for the accept loop.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept with a connection to ourselves.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(500));
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

impl Drop for PanelServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for PanelServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelServer")
            .field("addr", &self.addr)
            .finish()
    }
}

/// What a connection turned out to be, before its pool is charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Control,
    Ordinary,
}

/// Work handed to the bounded slow lane instead of blocking the accept loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlowTask {
    /// Nothing arrived yet while the ordinary pool is full; classify first so
    /// a genuine emergency stop can still reach its own pool.
    Classify,
    /// The ordinary pool is full; answer 503 and drain off the accept loop.
    Refuse,
    /// A control connection briefly waits for a slot to be released.
    WaitControl,
}

const CONTROL_PREFIX: &[u8] = b"POST /estop";

/// Classify by the first bytes of the request line.
fn classify(bytes: &[u8]) -> Class {
    if bytes.len() >= CONTROL_PREFIX.len()
        && bytes.starts_with(CONTROL_PREFIX)
        && matches!(bytes.get(CONTROL_PREFIX.len()), None | Some(b' ') | Some(b'?'))
    {
        Class::Control
    } else {
        Class::Ordinary
    }
}

/// Classify what the client already sent, without consuming it and without
/// blocking the accept loop.
fn peek_class(stream: &TcpStream) -> Option<Class> {
    stream.set_nonblocking(true).ok()?;
    let mut buffer = [0u8; 16];
    let peeked = stream.peek(&mut buffer);
    let _ = stream.set_nonblocking(false);
    match peeked {
        Ok(0) => None,
        Ok(read) => Some(classify(&buffer[..read])),
        Err(_) => None,
    }
}

/// Classify a connection that has not sent anything yet, waiting briefly.
fn peek_class_blocking(stream: &TcpStream, timeout: Duration) -> Option<Class> {
    stream.set_read_timeout(Some(timeout)).ok()?;
    let mut buffer = [0u8; 16];
    let peeked = stream.peek(&mut buffer);
    let _ = stream.set_read_timeout(None);
    match peeked {
        Ok(0) => None,
        Ok(read) => Some(classify(&buffer[..read])),
        Err(_) => None,
    }
}

/// Take a slot without exceeding the limit.
fn try_acquire(counter: &AtomicUsize, limit: usize) -> bool {
    if counter.fetch_add(1, Ordering::Relaxed) < limit {
        return true;
    }
    counter.fetch_sub(1, Ordering::Relaxed);
    false
}

/// Holds one charged connection slot and releases it on drop, including early
/// errors before `route` (socket option or `try_clone` failure) and unwinds.
struct ChargedSlot(Arc<AtomicUsize>);
impl Drop for ChargedSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Take a control slot, waiting for a release while the pool is briefly full.
///
/// A connection keeps its slot until its response is written, so a client that
/// reconnects at once can need two slots for a moment. An emergency stop is
/// never refused for a slot that is about to be free; it is only refused when
/// the pool stays full for the whole wait.
fn acquire_control(counter: &AtomicUsize, limit: usize) -> bool {
    let deadline = Instant::now() + CONTROL_WAIT;
    loop {
        if try_acquire(counter, limit) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn refuse(stream: &mut TcpStream, drain_timeout: Duration) {
    let _ = respond(
        stream,
        503,
        "text/plain; charset=utf-8",
        b"panel busy",
        &[],
    );
    // A refused connection is handled in the bounded slow lane, never on the
    // accept loop. Use one absolute wall-clock deadline, not a resettable
    // per-read timeout: a client trickling one small chunk per interval must
    // not hold the lane (and a following emergency stop) hostage.
    let deadline = Instant::now()
        .checked_add(drain_timeout.min(REFUSAL_DRAIN_TIMEOUT))
        .unwrap_or_else(Instant::now);
    let _ = drain(stream, deadline);
}

fn accept_loop(listener: TcpListener, context: Arc<Context>) {
    for stream in listener.incoming() {
        if context.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else {
            continue;
        };
        // Ordinary connections and emergency stops are counted separately, so
        // the total is `max_connections + max_control_connections` and ordinary
        // traffic can never spend the control slots. Nothing here may wait on a
        // client: classification, refusal drains and control-slot waits run in
        // the bounded slow lane instead.
        let class = match peek_class(&stream) {
            Some(class) => class,
            None if context.active.load(Ordering::Relaxed) >= context.max_connections => {
                // The ordinary pool is full and nothing has been sent yet;
                // this may still be an emergency stop, so classify it off the
                // accept loop rather than blocking here.
                schedule_slow(stream, &context, SlowTask::Classify);
                continue;
            }
            None => Class::Ordinary,
        };
        match class {
            Class::Control => {
                if try_acquire(&context.control_active, context.max_control_connections) {
                    spawn_connection(stream, &context, context.control_active.clone());
                } else {
                    schedule_slow(stream, &context, SlowTask::WaitControl);
                }
            }
            Class::Ordinary => {
                if try_acquire(&context.active, context.max_connections) {
                    spawn_connection(stream, &context, context.active.clone());
                } else {
                    schedule_slow(stream, &context, SlowTask::Refuse);
                }
            }
        }
    }
}

fn spawn_connection(mut stream: TcpStream, context: &Arc<Context>, counter: Arc<AtomicUsize>) {
    let connection = context.clone();
    let charged = counter.clone();
    let spawned = std::thread::Builder::new()
        .name("obs-panel-conn".to_string())
        .spawn(move || {
            let _ = handle(&mut stream, &connection, charged);
        });
    if spawned.is_err() {
        counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Run one slow task off the accept loop, or answer 503 immediately without
/// blocking when the bounded slow lane is already full.
fn schedule_slow(mut stream: TcpStream, context: &Arc<Context>, task: SlowTask) {
    if !try_acquire(&context.slow_active, MAX_SLOW_HANDLERS) {
        quick_refuse(&mut stream);
        return;
    }
    let connection = context.clone();
    let slow = context.slow_active.clone();
    let spawned = std::thread::Builder::new()
        .name("obs-panel-slow".to_string())
        .spawn(move || {
            let _slot = ChargedSlot(slow);
            let mut stream = stream;
            match task {
                SlowTask::Classify => classify_and_dispatch(stream, &connection),
                SlowTask::Refuse => refuse(&mut stream, connection.drain_timeout),
                SlowTask::WaitControl => wait_control_and_dispatch(stream, &connection),
            }
        });
    if spawned.is_err() {
        context.slow_active.fetch_sub(1, Ordering::Relaxed);
    }
}

fn classify_and_dispatch(mut stream: TcpStream, context: &Arc<Context>) {
    match peek_class_blocking(&stream, CLASSIFY_TIMEOUT) {
        Some(Class::Control) => {
            if try_acquire(&context.control_active, context.max_control_connections) {
                spawn_connection(stream, context, context.control_active.clone());
            } else {
                wait_control_and_dispatch(stream, context);
            }
        }
        Some(Class::Ordinary) => {
            if try_acquire(&context.active, context.max_connections) {
                spawn_connection(stream, context, context.active.clone());
            } else {
                refuse(&mut stream, context.drain_timeout);
            }
        }
        None => refuse(&mut stream, context.drain_timeout),
    }
}

fn wait_control_and_dispatch(mut stream: TcpStream, context: &Arc<Context>) {
    if acquire_control(&context.control_active, context.max_control_connections) {
        spawn_connection(stream, context, context.control_active.clone());
    } else {
        refuse(&mut stream, context.drain_timeout);
    }
}

/// Last-resort refusal when the bounded slow lane is full: never let a slow
/// reader block the accept loop.
fn quick_refuse(stream: &mut TcpStream) {
    let _ = stream.set_nonblocking(true);
    let _ = respond(stream, 503, "text/plain; charset=utf-8", b"panel busy", &[]);
}

/// Serve one connection. `charged` is the pool the accept loop charged; the
/// request line decides the pool it really belongs to.
fn handle(
    stream: &mut TcpStream,
    context: &Context,
    charged: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let mut charged = ChargedSlot(charged);
    let deadline = Instant::now() + context.connection_deadline;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let outcome = route(stream, &mut reader, context, deadline, &mut charged.0);
    // The slot covers request handling only. Release it before the trailing
    // drain, so an answered connection that lingers cannot keep a slot and
    // starve the next request or an emergency stop.
    drop(charged);
    // Read what the client is still sending before closing, so an early
    // rejection is delivered instead of a connection reset. Keep the drain
    // within both the configured bounded budget and the connection's own
    // wall-clock deadline; never wait for a client that will not close beyond
    // these bounds. The slot is already released above, so a slow draining
    // client cannot occupy a request or emergency-stop slot.
    // Use one absolute wall-clock deadline for the whole drain. A per-read
    // timeout is resettable by every trickled chunk and therefore is not a
    // total bound. The slot is already released above, so a slow draining
    // client cannot occupy a request or emergency-stop slot, and a broken
    // client cannot hold the worker beyond the configured budget or the
    // connection's original deadline.
    let now = Instant::now();
    let drain_deadline = deadline.min(
        now.checked_add(context.drain_timeout)
            .unwrap_or(deadline),
    );
    let _ = drain(reader.get_mut(), drain_deadline);
    outcome
}

fn route(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    context: &Context,
    deadline: Instant,
    charged: &mut Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let budget = |deadline: Instant| {
        READ_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()))
            + Duration::from_millis(1)
    };

    stream.set_read_timeout(Some(budget(deadline)))?;
    let mut line_buf = Vec::new();
    match read_line_bounded(reader, MAX_REQUEST_LINE, &mut line_buf) {
        Ok(Line::Eof) => return Ok(()),
        Ok(Line::TooLong) => {
            return respond(
                stream,
                414,
                "text/plain; charset=utf-8",
                b"request line too long",
                &[],
            );
        }
        Ok(Line::Ready) => {}
        Err(_) => {
            return respond(
                stream,
                408,
                "text/plain; charset=utf-8",
                b"request timeout",
                &[],
            );
        }
    };
    let Ok(request_line) = std::str::from_utf8(&line_buf) else {
        return respond(stream, 400, "text/plain; charset=utf-8", b"bad request", &[]);
    };
    let mut parts = request_line.trim_end_matches(['\r', '\n']).split(' ');
    let method_part = parts.next().unwrap_or_default();
    let target_part = parts.next().unwrap_or_default();
    let version_part = parts.next().unwrap_or_default();
    if method_part.is_empty() || target_part.is_empty() || !version_part.starts_with("HTTP/") {
        return respond(stream, 400, "text/plain; charset=utf-8", b"bad request", &[]);
    }
    let method = match method_part {
        "GET" => HttpMethod::Get,
        "POST" => HttpMethod::Post,
        _ => HttpMethod::Other,
    };
    let target = target_part.to_owned();

    // The accept loop charged a pool by peeking; the request line decides
    // which pool the connection really belongs to, so an emergency stop never
    // spends an ordinary slot and ordinary traffic never spends a control one.
    let control = method == HttpMethod::Post && target.split('?').next() == Some("/estop");
    let (wanted, limit) = if control {
        (&context.control_active, context.max_control_connections)
    } else {
        (&context.active, context.max_connections)
    };
    if !Arc::ptr_eq(wanted, charged) {
        let acquired = if control {
            acquire_control(wanted, limit)
        } else {
            try_acquire(wanted, limit)
        };
        if !acquired {
            return respond(stream, 503, "text/plain; charset=utf-8", b"panel busy", &[]);
        }
        charged.fetch_sub(1, Ordering::Relaxed);
        *charged = wanted.clone();
    }

    let mut host: Option<String> = None;
    let mut saw_content_length = false;
    let mut content_length: usize = 0;
    let mut expect_header: Option<bool> = None;
    let mut has_estop = false;
    let mut header_count = 0usize;
    let mut header_bytes = line_buf.len();
    loop {
        stream.set_read_timeout(Some(budget(deadline)))?;
        match read_line_bounded(reader, MAX_REQUEST_LINE, &mut line_buf) {
            Ok(Line::Eof) => break,
            Ok(Line::TooLong) => {
                return respond(
                    stream,
                    400,
                    "text/plain; charset=utf-8",
                    b"headers too large",
                    &[],
                );
            }
            Ok(Line::Ready) => {
                header_bytes += line_buf.len();
                if header_bytes > MAX_HEADER_BYTES {
                    return respond(
                        stream,
                        400,
                        "text/plain; charset=utf-8",
                        b"headers too large",
                        &[],
                    );
                }
                let Ok(line) = std::str::from_utf8(&line_buf) else {
                    return respond(
                        stream,
                        400,
                        "text/plain; charset=utf-8",
                        b"bad header",
                        &[],
                    );
                };
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    break;
                }
                if header_count >= MAX_HEADERS {
                    return respond(
                        stream,
                        400,
                        "text/plain; charset=utf-8",
                        b"too many headers",
                        &[],
                    );
                }
                header_count += 1;
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim();
                    let value = value.trim();
                    if host.is_none() && name.eq_ignore_ascii_case("host") {
                        host = Some(value.to_owned());
                    } else if !saw_content_length && name.eq_ignore_ascii_case("content-length") {
                        saw_content_length = true;
                        content_length = value.parse::<usize>().unwrap_or(0);
                    } else if expect_header.is_none() && name.eq_ignore_ascii_case("expect") {
                        expect_header = Some(value.eq_ignore_ascii_case("100-continue"));
                    } else if name.eq_ignore_ascii_case("x-hrt-estop") {
                        has_estop = true;
                    }
                }
            }
            Err(_) => {
                return respond(
                    stream,
                    408,
                    "text/plain; charset=utf-8",
                    b"request timeout",
                    &[],
                );
            }
        }
    }

    // DNS rebinding guard: only the loopback names of this server are served.
    let Some(host) = host.as_deref() else {
        return respond(stream, 400, "text/plain; charset=utf-8", b"missing host", &[]);
    };
    if !host_allowed(host, context.port, context.listen_ip) {
        return respond(stream, 403, "text/plain; charset=utf-8", b"forbidden host", &[]);
    }

    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target.as_str(), ""),
    };
    if !path.starts_with('/') {
        return respond(stream, 400, "text/plain; charset=utf-8", b"bad target", &[]);
    }
    let decoded = percent_decode(path);
    if has_traversal(path) || has_traversal(&decoded) || decoded.contains('\0') {
        return respond(stream, 404, "text/plain; charset=utf-8", b"not found", &[]);
    }

    if content_length > MAX_BODY_BYTES {
        return respond(stream, 413, "text/plain; charset=utf-8", b"body too large", &[]);
    }
    // Read the body before answering anything, so no response is lost to a
    // reset on unread input.
    if expect_header == Some(true) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    stream.set_read_timeout(Some(budget(deadline)))?;
    let mut request_body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut request_body).is_err() {
        if Instant::now() >= deadline {
            return respond(stream, 408, "text/plain; charset=utf-8", b"request timeout", &[]);
        }
        return respond(stream, 400, "text/plain; charset=utf-8", b"bad body", &[]);
    }
    if Instant::now() >= deadline {
        return respond(stream, 408, "text/plain; charset=utf-8", b"request timeout", &[]);
    }

    let raw = query_flag(query, "raw");
    match path {
        "/" => match method {
            HttpMethod::Get => respond(
                stream,
                200,
                "text/html; charset=utf-8",
                context.page.as_bytes(),
                &[],
            ),
            _ => respond(
                stream,
                405,
                "text/plain; charset=utf-8",
                b"method not allowed",
                &[("Allow", "GET")],
            ),
        },
        "/summary" => match method {
            HttpMethod::Get => {
                let mut projection = context
                    .projection
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                fold(&context.bus, &mut projection);
                let summary = projection.summary_with_dropped(context.bus.dropped());
                drop(projection);
                let body = serde_json::to_vec(&summary_json(&summary, raw))
                    .unwrap_or_else(|_| b"{}".to_vec());
                respond(stream, 200, "application/json; charset=utf-8", &body, &[])
            }
            _ => respond(
                stream,
                405,
                "text/plain; charset=utf-8",
                b"method not allowed",
                &[("Allow", "GET")],
            ),
        },
        "/events" => match method {
            HttpMethod::Get => {
                let since = match query_value(query, "since") {
                    Some(value) if value.trim().is_empty() => 0,
                    Some(value) => match value.parse::<u64>() {
                        Ok(value) => value,
                        Err(_) => {
                            return respond(
                                stream,
                                400,
                                "text/plain; charset=utf-8",
                                b"bad since",
                                &[],
                            );
                        }
                    },
                    None => 0,
                };
                let (batch, stats) = context.bus.snapshot_with_stats(since);
                let events: Vec<Value> = batch
                    .iter()
                    .map(|event| event_json(event, raw))
                    .collect();
                let payload = json!({
                    "since": since,
                    "latest": stats.latest_seq,
                    "dropped": stats.dropped,
                    "raw": raw,
                    "events": events,
                });
                let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
                respond(stream, 200, "application/json; charset=utf-8", &body, &[])
            }
            _ => respond(
                stream,
                405,
                "text/plain; charset=utf-8",
                b"method not allowed",
                &[("Allow", "GET")],
            ),
        },
        "/estop" => match method {
            HttpMethod::Post => {
                // A custom header makes the request non-simple, so a page on
                // another origin cannot fire the stop without a preflight
                // this server never answers.
                if !has_estop {
                    return respond(
                        stream,
                        403,
                        "text/plain; charset=utf-8",
                        b"missing x-hrt-estop header",
                        &[],
                    );
                }
                let remote = stream
                    .peer_addr()
                    .unwrap_or_else(|_| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
                (context.estop)(EstopRequest {
                    reason: reason_from(&request_body),
                    source: "panel".to_string(),
                    remote,
                });
                respond(
                    stream,
                    200,
                    "application/json; charset=utf-8",
                    br#"{"ok":true}"#,
                    &[],
                )
            }
            _ => respond(
                stream,
                405,
                "text/plain; charset=utf-8",
                b"method not allowed",
                &[("Allow", "POST")],
            ),
        },
        _ => respond(stream, 404, "text/plain; charset=utf-8", b"not found", &[]),
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = String::with_capacity(512);
    let _ = write!(
        head,
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; \
         style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'\r\n",
        reason(status),
        body.len()
    );
    for (name, value) in extra {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Read one line into `line`, refusing to buffer more than `max` bytes.
fn read_line_bounded(
    reader: &mut BufReader<TcpStream>,
    max: usize,
    line: &mut Vec<u8>,
) -> std::io::Result<Line> {
    line.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                Line::Eof
            } else {
                Line::Ready
            });
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if line.len() + take > max {
            return Ok(Line::TooLong);
        }
        line.extend_from_slice(&available[..take]);
        let complete = available[take - 1] == b'\n';
        reader.consume(take);
        if complete {
            return Ok(Line::Ready);
        }
    }
}

/// Discard what the client is still sending, within a bounded budget.
/// Discard bounded input after a response until the client closes or the one
/// absolute wall-clock `deadline` is reached. The read timeout is only ever
/// the remaining slice of that same deadline, checked again before every read
/// and after every successful one: a trickle of small chunks cannot extend the
/// total drain by resetting a per-read timeout. No duration floor is added; a
/// sub-millisecond remainder stops before reading rather than exceeding the
/// deadline.
fn drain(stream: &mut TcpStream, deadline: Instant) -> std::io::Result<()> {
    let mut scratch = [0u8; 4096];
    let mut total = 0;
    while total < MAX_DRAIN_BYTES {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        if remaining < Duration::from_millis(1) {
            break;
        }
        if stream.set_read_timeout(Some(remaining)).is_err() {
            break;
        }
        match stream.read(&mut scratch) {
            Ok(0) => break,
            Ok(read) => total += read,
            Err(_) => break,
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Ok(())
}

fn query_value<'a>(query: &'a str, name: &str) -> Option<Cow<'a, str>> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key == name).then(|| percent_decode(value))
        })
}

fn query_flag(query: &str, name: &str) -> bool {
    query_value(query, name)
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn percent_decode(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(input);
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 3 <= bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                Some(byte) => {
                    out.push(byte);
                    index += 3;
                }
                None => {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

fn has_traversal(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| segment == "..")
}

fn host_allowed(host: &str, port: u16, listen_ip: IpAddr) -> bool {
    let host = host.trim();
    let (name, port_part) = if let Some(rest) = host.strip_prefix('[') {
        let Some((name, after)) = rest.split_once(']') else {
            return false;
        };
        let port_part = if after.is_empty() {
            None
        } else if let Some(port) = after.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        };
        (name, port_part)
    } else {
        match host.rsplit_once(':') {
            Some((name, port_part)) => (name, Some(port_part)),
            None => (host, None),
        }
    };
    let name_is_bound_ip = name.parse::<IpAddr>().is_ok_and(|ip| ip == listen_ip);
    let name_is_localhost = listen_ip.is_loopback() && name.eq_ignore_ascii_case("localhost");
    if !name_is_bound_ip && !name_is_localhost {
        return false;
    }
    match port_part {
        Some(value) => value.parse::<u16>().is_ok_and(|given| given == port),
        None => port == 80,
    }
}

fn reason_from(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("reason").and_then(Value::as_str).map(str::to_owned))
        .map(|reason| reason.chars().take(256).collect())
        .unwrap_or_else(|| "panel".to_string())
}

/// One event on the wire. Without `raw`, `data` keeps only the fields the
/// projection reads and the config diff keeps only its paths.
fn event_json(event: &ObsEvent, raw: bool) -> Value {
    json!({
        "seq": event.seq,
        "at_us": event.at_us,
        "kind": event.kind.as_str(),
        "trigger": event.trigger_ref(),
        "round": event.round,
        "data": if raw { event.data.clone() } else { sanitize_data(&event.data) },
    })
}

fn sanitize_data(data: &Value) -> Value {
    let Some(map) = data.as_object() else {
        return Value::Null;
    };
    let mut out = Map::new();
    for (field, value) in map {
        if EVENT_DATA_FIELDS.binary_search(&field.as_str()).is_ok() {
            let cleaned = if field == "changes" {
                sanitize_changes(value)
            } else {
                value.clone()
            };
            out.insert(field.clone(), cleaned);
        }
    }
    Value::Object(out)
}

fn sanitize_changes(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return Value::Array(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(path) = item.get("path").and_then(Value::as_str) {
            let mut obj = Map::new();
            obj.insert("path".to_owned(), Value::String(path.to_owned()));
            out.push(Value::Object(obj));
        }
    }
    Value::Array(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HttpMethod {
    Get,
    Post,
    Other,
}

/// Summary on the wire. Without `raw`, config diffs lose their before and
/// after values, which may carry page text.
fn summary_json(summary: &Summary, raw: bool) -> Value {
    let mut value = serde_json::to_value(summary).unwrap_or(Value::Null);
    if raw {
        if let Some(rows) = value.get_mut("triggers").and_then(Value::as_array_mut) {
            for (row, trigger) in rows.iter_mut().zip(&summary.triggers) {
                row["group"] = json!(trigger.group);
                row["labels"] = json!(trigger.labels);
            }
        }
        return value;
    }
    let Some(changes) = value
        .get_mut("config_changes")
        .and_then(Value::as_array_mut)
    else {
        return value;
    };
    for change in changes {
        let Some(fields) = change.get_mut("changes").and_then(Value::as_array_mut) else {
            continue;
        };
        for field in fields {
            if let Some(object) = field.as_object_mut() {
                object.remove("before");
                object.remove("after");
            }
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_data_fields_is_sorted_for_binary_search() {
        assert!(EVENT_DATA_FIELDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn charged_connection_slot_is_released_when_the_guard_drops() {
        let counter = Arc::new(AtomicUsize::new(1));
        let slot = ChargedSlot(counter.clone());
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        drop(slot);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn host_guard_matches_the_bound_loopback_address() {
        let v4 = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        assert!(host_allowed("127.0.0.2:8080", 8080, v4));
        assert!(host_allowed("localhost:8080", 8080, v4));
        assert!(!host_allowed("127.0.0.1:8080", 8080, v4));
        assert!(!host_allowed("127.0.0.2:8081", 8080, v4));
        let v6: IpAddr = "::1".parse().unwrap();
        assert!(host_allowed("[::1]:8080", 8080, v6));
        assert!(host_allowed("[::1]", 80, v6));
        assert!(!host_allowed("[::2]:8080", 8080, v6));
        assert!(!host_allowed("[::1]:8081", 8080, v6));
    }

    fn get_summary(addr: SocketAddr, host: &str) -> String {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("panel is listening");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        write!(
            stream,
            "GET /summary HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .expect("request written");
        let mut response = Vec::new();
        loop {
            let mut buf = [0u8; 512];
            let read = stream.read(&mut buf).expect("response read");
            if read == 0 {
                break;
            }
            response.extend_from_slice(&buf[..read]);
            if response.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    #[test]
    fn panel_url_and_host_guard_follow_the_bound_loopback_address() {
        let mut server = PanelServer::bind_addr(
            EventBus::default(),
            SocketAddr::from(([127, 0, 0, 2], 0)),
            Arc::new(|_| {}),
        )
        .expect("a loopback address is accepted");
        let addr = server.local_addr();
        assert_eq!(server.url(), format!("http://{addr}/"));
        let served = get_summary(addr, &addr.to_string());
        assert!(
            served.starts_with("HTTP/1.1 200"),
            "the bound loopback Host is served: {served}"
        );
        let refused = get_summary(addr, &format!("127.0.0.1:{}", addr.port()));
        assert!(
            refused.starts_with("HTTP/1.1 403"),
            "a different loopback Host is refused: {refused}"
        );
        server.shutdown();
    }
}
