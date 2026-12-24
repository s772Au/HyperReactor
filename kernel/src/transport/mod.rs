//! Model transport: request construction, SSE parsing, cancellation and
//! connection reuse behind the `ModelTransport` trait.
//!
//! Owned by task T-M1. See `docs/ARCHITECTURE.md` section 8 and
//! `docs/TRANSPORT.md` for the request shape, the event table, error
//! handling, cancellation semantics and connection reuse.
//!
//! Layout:
//!
//! * [`sse`] — incremental Server-Sent Events parser, independent of any
//!   transport; it can be fed from an in-memory reader.
//! * [`events`] — Responses event mapping onto [`TransportEvent`].
//! * [`request`] — request body construction and per-provider differences.
//! * [`pump`] — drives a reader through the parser and the mapper while
//!   honouring cancellation, interruption and timeouts.
//! * [`http`] — backend trait, single-flight lanes and the worker thread.
//! * `ureq_backend` — the ureq implementation of the backend (feature `ureq`).
//! * [`testing`] — scripted transport for end-to-end tests.

mod dispatch;
#[doc(hidden)]
pub use dispatch::DispatchRequest;
pub(crate) use dispatch::{ImageSlots, OriginToken, PreparedImageUrl};
mod events;
mod http;
mod pump;
mod request;
pub mod routing;
mod sse;
#[cfg(feature = "ureq")]
mod ureq_backend;

pub mod testing;

pub use events::{MAPPED_EVENTS, MapStatus, ResponseMapper};
pub use http::{
    BackendFactory, HttpBackend, HttpBody, HttpFailure, HttpFailureKind, HttpRequest, HttpTransport,
    LaneLimits, TransportStats,
};
pub use pump::{PumpOptions, PumpReport, StreamEnd, pump};
pub use request::{ModelRule, ProviderConfig, build_body};
pub use routing::{InputModality, ModelCapabilities, ModelRoute, ModelRouter};
pub use sse::{SseError, SseFrame, SseLimits, SseParser, SseStats, parse_all};
#[cfg(feature = "ureq")]
pub use ureq_backend::UreqBackend;

use serde_json::Value;
use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};

/// One model request. The transport is streaming only, so `stream` must be
/// `true`; the field exists because the contract carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRequest {
    pub model: String,
    pub provider: String,
    /// Responses input items, in order.
    pub input: Vec<Value>,
    pub tools: Option<Vec<Value>>,
    pub tool_choice: Option<String>,
    /// Protocol instructions the host wrote for Compact / Symbols rounds.
    pub instructions: Option<String>,
    pub effort: Option<String>,
    pub max_output: Option<u32>,
    pub stream: bool,
}

impl ModelRequest {
    /// A streaming request with no tools, no effort and no output limit.
    pub fn new(model: impl Into<String>, provider: impl Into<String>, input: Vec<Value>) -> Self {
        Self {
            model: model.into(),
            provider: provider.into(),
            input,
            tools: None,
            tool_choice: None,
            instructions: None,
            effort: None,
            max_output: None,
            stream: true,
        }
    }

    /// A streaming request whose input is one user message with one text block.
    pub fn text(model: impl Into<String>, provider: impl Into<String>, text: &str) -> Self {
        Self::new(
            model,
            provider,
            vec![serde_json::json!({
                "role": "user",
                "content": [{"type": "input_text", "text": text}]
            })],
        )
    }
}

/// What the transport delivers to the host, one Responses event at a time.
///
/// A stream ends with exactly one terminal event ([`Completed`](Self::Completed)
/// or [`Failed`](Self::Failed)) or with [`Cancelled`](Self::Cancelled) when
/// the request's own token was cancelled. A cancellation is not a failure.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportEvent {
    TextDelta(String),
    ItemAdded(Value),
    ItemDone(Value),
    FunctionArgsDelta {
        call_id: String,
        delta: String,
    },
    FunctionArgsDone {
        call_id: String,
        name: String,
        arguments: String,
    },
    ReasoningDelta(String),
    Completed {
        usage: Option<Value>,
    },
    Failed {
        error: String,
    },
    /// The request was cancelled through its own `CancelToken`. An upstream
    /// error whose message happens to say "cancelled" stays a `Failed`.
    Cancelled,
    Other {
        event: String,
        data: Value,
    },
}

impl TransportEvent {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed { .. } | Self::Failed { .. } | Self::Cancelled
        )
    }

    /// Variant name, for logs and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::TextDelta(_) => "TextDelta",
            Self::ItemAdded(_) => "ItemAdded",
            Self::ItemDone(_) => "ItemDone",
            Self::FunctionArgsDelta { .. } => "FunctionArgsDelta",
            Self::FunctionArgsDone { .. } => "FunctionArgsDone",
            Self::ReasoningDelta(_) => "ReasoningDelta",
            Self::Completed { .. } => "Completed",
            Self::Failed { .. } => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Other { .. } => "Other",
        }
    }
}

/// The seam between the host and model I/O. `stream_into` returns immediately;
/// the blocking work happens on a transport-owned thread. Every event goes
/// through the [`EventSink`] the host hands in: there is no bare sender to
/// forget, so no event can reach the host without being counted and announced.
pub trait ModelTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink);

    /// Whether this route can consume shared prepared-image slots during
    /// preflight and serialization. Only routes that explicitly opt in receive
    /// them; everything else is assembled with complete owned strings from the
    /// start, avoiding placeholder creation followed by materialization.
    #[doc(hidden)]
    fn supports_shared_dispatch(&self, _provider: &str, _model: &str) -> bool {
        false
    }

    /// Host-only preflight. A custom transport must see all bytes even when
    /// it inspects the input during validation, before durable dispatch.
    #[doc(hidden)]
    fn check_dispatch(&self, req: &mut DispatchRequest) -> Result<(), String> {
        self.check_request(req.materialize())
    }

    /// Backwards-compatible dispatch for transports expecting owned JSON.
    #[doc(hidden)]
    fn stream_dispatch(&self, req: DispatchRequest, cancel: CancelToken, sink: EventSink) {
        self.stream_into(req.into_owned(), cancel, sink);
    }

    /// The same stream for a caller that only collects events: nothing is
    /// counted, nothing is announced, and closing is not reported. The host
    /// uses [`ModelTransport::stream_into`] with its own sink.
    fn stream(&self, req: ModelRequest, cancel: CancelToken) -> Receiver<TransportEvent> {
        let (sink, rx, _, _) = EventSink::new(|| {});
        self.stream_into(req, cancel, sink);
        rx
    }

    /// Whether this transport can serve the `(provider, model)` pair before a
    /// stream is opened. The default accepts anything so single-end test
    /// doubles keep working; a router or a provider-bound transport rejects a
    /// mismatch here.
    fn route_ok(&self, _provider: &str, _model: &str) -> Result<(), String> {
        Ok(())
    }

    /// Full pre-send validation. The transport checks its provider rules
    /// (model and effort whitelists, output cap) without opening a stream.
    fn check_request(&self, _req: &ModelRequest) -> Result<(), String> {
        Ok(())
    }

    /// Declared input modalities of a route; `None` when the transport makes
    /// no declaration and the host keeps the legacy capabilities.
    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        None
    }
}

/// The sending end of one model stream; the host owns the receiving end.
///
/// * an event is counted **before** it is sent, so the host never sees a
///   count that is still zero for an event it can already take;
/// * the host is woken after every event;
/// * when the **last** clone is dropped the channel closes, the stream is
///   marked closed and the host is woken once more — a stream that is over
///   has to settle even when its queue is empty and nothing else will come.
pub struct EventSink {
    inner: Arc<SinkInner>,
}

struct SinkInner {
    tx: Mutex<Option<Sender<TransportEvent>>>,
    backlog: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl EventSink {
    /// A sink with its receiving end and the two counters the host reads.
    pub fn new(
        wake: impl Fn() + Send + Sync + 'static,
    ) -> (
        Self,
        Receiver<TransportEvent>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    ) {
        let (tx, rx) = channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let sink = Self {
            inner: Arc::new(SinkInner {
                tx: Mutex::new(Some(tx)),
                backlog: backlog.clone(),
                closed: closed.clone(),
                wake: Box::new(wake),
            }),
        };
        (sink, rx, backlog, closed)
    }

    /// Send one event: counted before it is sent, announced after. `false`
    /// when the receiving end is gone; the count is taken back then.
    pub fn send(&self, event: TransportEvent) -> bool {
        self.inner.backlog.fetch_add(1, Ordering::SeqCst);
        let sent = match self
            .inner
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            Some(tx) => tx.send(event).is_ok(),
            None => false,
        };
        if !sent {
            self.inner.backlog.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        (self.inner.wake)();
        true
    }

    /// Events sent and not yet taken by the host.
    pub fn backlog(&self) -> Arc<AtomicUsize> {
        self.inner.backlog.clone()
    }

    /// Set once the last clone of this sink is dropped.
    pub fn closed(&self) -> Arc<AtomicBool> {
        self.inner.closed.clone()
    }
}

impl Clone for EventSink {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl Drop for SinkInner {
    fn drop(&mut self) {
        // The last clone is gone: close the channel, then say so, then wake.
        let _ = self.tx.lock().unwrap_or_else(PoisonError::into_inner).take();
        self.closed.store(true, Ordering::SeqCst);
        (self.wake)();
    }
}

/// Single-request cancellation with confirmation.
///
/// `cancel` only requests. The transport confirms by closing its read end and
/// calling [`acknowledge`](Self::acknowledge); after that no further event
/// can arrive. Cancelling twice is harmless.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    // Request-scoped side channel. No extra stream item, wakeup, or change
    // to the clock used to mark the first response byte.
    connection: std::sync::OnceLock<(u64, bool)>,
    cancelled: AtomicBool,
    state: Mutex<CancelState>,
    acknowledged: Condvar,
}

#[derive(Default)]
struct CancelState {
    hooks: HashMap<u64, Box<dyn FnOnce() + Send>>,
    next_hook: u64,
    acknowledged: bool,
}

impl CancelToken {
    /// New direct connection duration (microseconds) and whether TLS was used.
    pub fn direct_connection(&self) -> Option<(u64, bool)> {
        self.inner.connection.get().copied()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Interrupt hooks run on the calling thread and
    /// must not block.
    pub fn cancel(&self) {
        if self.inner.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let hooks = std::mem::take(&mut self.lock().hooks);
        for (_, hook) in hooks {
            hook();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// The transport closed its read end: no further event can arrive.
    pub fn is_acknowledged(&self) -> bool {
        self.lock().acknowledged
    }

    /// Called by a transport once its read end is closed and the terminal
    /// event, if any, has been sent.
    pub fn acknowledge(&self) {
        let mut state = self.lock();
        if !state.acknowledged {
            state.acknowledged = true;
            self.inner.acknowledged.notify_all();
        }
    }

    /// Waits for the transport's confirmation. Returns `false` on timeout.
    pub fn wait_acknowledged(&self, timeout: Duration) -> bool {
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        let mut state = self.lock();
        while !state.acknowledged {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self
                .inner
                .acknowledged
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Registers an interrupt that runs once, on the thread that cancels.
    /// Returns `None` when the token is already cancelled.
    pub(crate) fn arm(&self, hook: impl FnOnce() + Send + 'static) -> Option<u64> {
        let mut state = self.lock();
        if self.inner.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let id = state.next_hook;
        state.next_hook = state.next_hook.wrapping_add(1);
        state.hooks.insert(id, Box::new(hook));
        Some(id)
    }

    pub(crate) fn disarm(&self, id: u64) -> bool {
        self.lock().hooks.remove(&id).is_some()
    }

    fn lock(&self) -> MutexGuard<'_, CancelState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .field("acknowledged", &self.is_acknowledged())
            .finish()
    }
}

/// Failures the transport itself classifies. The `Display` text is what a
/// stream's terminal `Failed` event carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    UnknownProvider {
        requested: String,
        available: String,
    },
    Unsupported(&'static str),
    ModelNotAllowed {
        model: String,
        provider: String,
    },
    EffortNotAllowed {
        model: String,
        effort: String,
    },
    OutputLimit {
        requested: u32,
        limit: u32,
    },
    Http {
        status: u16,
        detail: Option<String>,
    },
    Connect(String),
    Timeout(&'static str),
    Protocol(String),
    Interrupted(String),
    /// Every lane was busy for the whole wait.
    Busy {
        lanes: usize,
        waited_ms: u64,
    },
    TooLarge,
    Backend(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownProvider {
                requested,
                available,
            } => {
                write!(
                    f,
                    "unknown provider {requested}, this transport serves {available}"
                )
            }
            Self::Unsupported(what) => write!(f, "unsupported request: {what}"),
            Self::ModelNotAllowed { model, provider } => {
                write!(f, "model {model} is not allowed by provider {provider}")
            }
            Self::EffortNotAllowed { model, effort } => {
                write!(f, "effort {effort} is not allowed for model {model}")
            }
            Self::OutputLimit { requested, limit } => {
                write!(
                    f,
                    "max_output_tokens {requested} exceeds the provider limit {limit}"
                )
            }
            Self::Http {
                status,
                detail: Some(detail),
            } => write!(f, "HTTP {status}: {detail}"),
            Self::Http {
                status,
                detail: None,
            } => write!(f, "HTTP {status}"),
            Self::Connect(detail) => write!(f, "connection failed: {detail}"),
            Self::Timeout(phase) => write!(f, "{phase} timeout"),
            Self::Protocol(detail) => write!(f, "invalid event: {detail}"),
            Self::Interrupted(detail) => write!(f, "incomplete stream: {detail}"),
            Self::Busy { lanes, waited_ms } => {
                write!(
                    f,
                    "transport busy: {lanes} lanes in flight, waited {waited_ms} ms"
                )
            }
            Self::TooLarge => f.write_str("stream too large"),
            Self::Backend(detail) => write!(f, "transport failure: {detail}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Bearer credential. Never formatted, logged or copied into error text.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn bearer(key: &str) -> Self {
        Self(format!("Bearer {}", key.trim()))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Replaces the bearer token wherever a text carries it.
    pub(crate) fn scrub(&self, text: &str) -> String {
        let token = self
            .expose()
            .strip_prefix("Bearer ")
            .unwrap_or(self.expose())
            .trim();
        if token.is_empty() {
            text.to_owned()
        } else {
            text.replace(token, "[redacted]")
        }
    }

    /// Last line of defence: a backend or a server that echoed the header
    /// must not put the token into an error.
    pub(crate) fn scrub_error(&self, error: TransportError) -> TransportError {
        match error {
            TransportError::Http { status, detail } => TransportError::Http {
                status,
                detail: detail.map(|detail| self.scrub(&detail)),
            },
            TransportError::Connect(detail) => TransportError::Connect(self.scrub(&detail)),
            TransportError::Protocol(detail) => TransportError::Protocol(self.scrub(&detail)),
            TransportError::Interrupted(detail) => TransportError::Interrupted(self.scrub(&detail)),
            TransportError::Backend(detail) => TransportError::Backend(self.scrub(&detail)),
            other => other,
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

/// Shortens untrusted text for an error message: control characters become
/// spaces and the result is cut to `max` characters.
pub(crate) fn sanitize(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if out.chars().count() > max {
        out = out.chars().take(max).collect();
    }
    out
}
