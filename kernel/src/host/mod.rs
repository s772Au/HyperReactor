//! Host: scheduler driver, round executors (program and model), protocol
//! parsers, intent-to-effect scheduling, observability and host configuration.
//!
//! Owned by tasks T04, T05 and T07. See `docs/ARCHITECTURE.md` sections 5, 6
//! and 9, and `docs/HOST.md` for the loop, the thread model, the round
//! lifecycle, the device bridge, pre-roll and emergency stop.
//!
//! The host is the single writer. It never sleeps on the scheduling thread,
//! never blocks on a device or a model, and never reads a system clock inside
//! a step: monotonic microseconds are injected (`Host::step(now)`).
pub mod assembly;
pub mod audit_index;
pub mod audit_journal;
pub mod goals;
pub mod change_watch;
pub mod config;
pub mod device_bridge;
mod guards;
pub mod intent;
pub mod intents;
pub mod llm;
pub mod macro_host;
pub mod notices;
pub mod payload_budget;
pub mod parser;
pub mod preroll;
pub mod program;
pub mod recovery;
pub mod round;
pub mod scene;
pub mod testing;
pub mod trace;
pub mod tracking;
pub mod view;
pub mod vision_feed;

use crate::{
    Decision, Handle, Kernel, Outcome, Ring, Turn,
    adapter::{self, Device},
    admission::{Refusal, RefusalRecord},
    contract::{
        ConfigEventKind, TriggerConfig,
        config::{RpmClass, SampleAt, TargetKind},
    },
    harness::Harness,
    obs::{EventBus, EventKind},
    programs::Invocation,
    tools::Stream,
    transport::ModelTransport,
    triggers::{RegisterError, Target},
    wait::DeadlineWait,
};
use config::HostConfig;
use device_bridge::{BridgeContext, BridgeEvent, DeviceBridge, NullOutput, OutputSink};
use llm::ModelRound;
use preroll::PreRoll;
use program::{tools, FrameStore, InProcRunner, ProgramRegistry, ProgramRunner, ToolState};
use round::{Phase, RoundId, RoundKind, RoundOriginHint, RoundState, RoundTable};
use scene::SceneState;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};


/// Bounded identity of a used frame URL for host-local evidence provenance.
/// The map is trusted in-process metadata (never model supplied); collisions
/// are 64-bit SipHash + length and only ever fail closed by using an older age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ImageEvidenceKey {
    pub(crate) hash: u64,
    pub(crate) len: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageEvidenceStamp {
    pub(crate) captured_us: u64,
    pub(crate) deadline_us: Option<u64>,
}

/// A used image this assembly read, to remember in the Host's evidence index.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UsedImageEvidence {
    pub(crate) key: ImageEvidenceKey,
    pub(crate) captured_us: u64,
    pub(crate) deadline_us: Option<u64>,
}

pub(crate) fn image_evidence_key(url: &str) -> ImageEvidenceKey {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    ImageEvidenceKey { hash: hasher.finish(), len: url.len() }
}

/// Monotonic microseconds for `Host::run`. A step never reads it: `step` takes
/// the time it is given (ARCHITECTURE I5).
pub trait Clock: Send + Sync {
    fn now_us(&self) -> u64;
}

/// Wall monotonic clock, for a host process.
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// A clock a test advances by hand.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    pub fn new(start_us: u64) -> Self {
        Self {
            now: AtomicU64::new(start_us),
        }
    }

    /// The current reading, in microseconds.
    pub fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    pub fn set(&self, now_us: u64) {
        self.now.store(now_us, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_us: u64) -> u64 {
        self.now.fetch_add(delta_us, Ordering::SeqCst) + delta_us
    }
}

impl Clock for ManualClock {
    fn now_us(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Stop and wake handle of a host loop. The host owns one; every producer
/// that can make progress outside a timer — a device receipt, a program
/// message, a transport event, the panel — wakes it through [`StopHandle::wake`],
/// and the owner stops it through [`StopHandle::stop`].
///
/// A wait is never lost: the waiter reads the generation, computes its
/// deadline, and only then waits; a wake that happens between those two steps
/// changes the generation, which the wait checks before it blocks.
///
/// The blocking primitive is [`DeadlineWait`] (`kernel/src/wait.rs`,
/// `docs/WAIT.md`): on Windows a high-resolution waitable timer, elsewhere a
/// condition variable. Every clone shares one generation and one notification
/// object.
#[derive(Clone, Default)]
pub struct StopHandle {
    inner: DeadlineWait,
}

impl StopHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// The generation a waiter compares against. Read it *before* computing
    /// the deadline, so a wake between the two is never lost.
    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }

    /// Wake a sleeping host without stopping it.
    pub fn wake(&self) {
        self.inner.wake();
    }

    /// Stop the loop. It finishes the pass it is in and returns.
    pub fn stop(&self) {
        self.inner.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.is_stopped()
    }

    /// Wait until the generation differs from `seen`, the handle is stopped,
    /// or `timeout` elapses. `None` waits until one of the first two happens:
    /// a wake is never swallowed. The timeout is measured from entry, so a
    /// wake-up that was not meant for this waiter does not extend it. Why the
    /// wait returned stays inside the handle.
    pub fn wait(&self, timeout: Option<Duration>, seen: u64) {
        match timeout.and_then(|timeout| Instant::now().checked_add(timeout)) {
            Some(deadline) => {
                self.inner.wait_until(deadline, seen);
            }
            // A deadline past the range of the monotonic clock: only a
            // notification ends the wait, as before.
            None => {
                self.inner.wait(seen);
            }
        }
    }
}

/// Bounded cross-thread mailbox of non-Stop voice indications. Stop itself is
/// an atomic latch and never waits for this mailbox capacity.
const VOICE_MAILBOX_CAPACITY: usize = 64;

/// Why a trusted local sidecar could not hand an indication to the host thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceSendError { MailboxFull }

pub(crate) struct VoiceControlShared {
    /// Highest-priority Stop latch. Set by any producer thread; the host swaps
    /// it to false and turns it into the one existing Host::estop.
    stop_latched: AtomicBool,
    pending: Mutex<VecDeque<crate::voice::VoiceIndication>>,
    wake: StopHandle,
}
impl VoiceControlShared {
    fn new(wake: StopHandle) -> Self {
        Self { stop_latched: AtomicBool::new(false), pending: Mutex::new(VecDeque::new()), wake }
    }
    fn clear(&self) {
        self.stop_latched.store(false, Ordering::SeqCst);
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }
}

/// Cross-thread handle for the trusted local voice gate/embedder. It owns no
/// &mut Host: Stop only sets an AtomicBool and wakes the host loop; Query and
/// Redirect go into a bounded mailbox drained by the host step/drive. Models,
/// pages and signals only ever hold textual data and cannot call this API.
#[derive(Clone)]
pub struct VoiceControlHandle {
    shared: Arc<VoiceControlShared>,
}

impl VoiceControlHandle {
    /// Submit a gate-constructed indication. Stop is an atomic latch (always
    /// accepted, even when the non-Stop mailbox is full); other kinds return
    /// MailboxFull when the bounded queue is full.
    pub fn submit(&self, indication: crate::voice::VoiceIndication) -> Result<(), VoiceSendError> {
        if matches!(indication.kind(), crate::voice::VoiceKind::Stop { .. }) {
            self.request_stop();
            return Ok(());
        }
        let mut pending = self.shared.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.len() >= VOICE_MAILBOX_CAPACITY {
            return Err(VoiceSendError::MailboxFull);
        }
        pending.push_back(indication);
        drop(pending);
        self.shared.wake.wake();
        Ok(())
    }

    pub fn send(&self, indication: crate::voice::VoiceIndication) -> Result<(), VoiceSendError> {
        self.submit(indication)
    }

    /// Latch a local emergency stop and wake Host::run. Returns true on the
    /// transition from no pending Stop to latched. Multiple Stop calls are
    /// idempotent; Host::estop still settles at most once.
    pub fn request_stop(&self) -> bool {
        let fresh = !self.shared.stop_latched.swap(true, Ordering::SeqCst);
        self.shared.wake.wake();
        fresh
    }

    pub fn stop(&self) -> bool { self.request_stop() }

    pub fn wake(&self) { self.shared.wake.wake(); }
}

/// Admission retry bookkeeping for the oldest pending voice Query.
#[derive(Debug, Clone, Copy)]
struct VoiceRetry {
    release_epoch: u64,
    at: Option<u64>,
    reason: Option<Refusal>,
}

/// Outcome of trying the oldest pending voice Query.
enum VoiceAttempt {
    Started { round: u64 },
    Queued { reason: String },
    Rejected { reason: String },
}

/// Scheduler passes one step may run before the remaining due items are
/// deferred. Every pass that starts a round is progress, so this only bounds
/// a pathological cycle inside a single step.
const STEP_PASSES: usize = 64;

/// Retry interval for an item the scheduler refused twice in a row without
/// an explanation the host knows (see `defer_unexplained`).
const UNEXPLAINED_RETRY_US: u64 = 10_000;

/// How long a model round that needs a fresh SQL view may wait for the
/// archive writer before it is failed with an explicit visibility reason.
#[cfg(feature = "sqlite")]
const ARCHIVE_WAIT_TIMEOUT_US: u64 = 1_000_000;
/// Interval at which a deferred model round rechecks the non-blocking writer.
#[cfg(feature = "sqlite")]
const ARCHIVE_RETRY_US: u64 = 1_000;
/// Minimum host-clock gap between writer restart attempts for one waiting round.
#[cfg(feature = "sqlite")]
const ARCHIVE_RECOVERY_INTERVAL_US: u64 = 100_000;

/// A root grant named exactly `read` or `get` (optionally level-marked with
/// `@`/`@@`) is the production entry that also grants archive Read on the
/// target's branch. A field-qualified grant (`read:<path>` / `get:<path>`) is
/// deliberately excluded: it stays only in the Harness and never widens into
/// a whole-branch archive Read exposing every field and node.
fn root_read_op(op: &str) -> bool {
    let op = op.trim().trim_start_matches('@');
    // A field-qualified `read:<path>` or `get:<path>` stays a field grant in
    // the Harness. It must never widen into an unrestricted archive branch
    // Read (which would expose every field and every node of the branch).
    !op.contains(':') && matches!(op, "read" | "get")
}

/// Bounded per-source Program text. Text is held by the host for the most
/// recent invocation only; sources beyond the cap are evicted oldest-first,
/// and each source keeps at most [`MAX_PROGRAM_OUTPUT_BYTES`] bytes.
pub(crate) const MAX_PROGRAM_OUTPUT_BYTES: usize = 4096;
pub(crate) const MAX_PROGRAM_OUTPUT_SOURCES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgramTextState {
    Ready,
    Empty,
    Failed(String),
}

#[derive(Debug, Clone)]
pub(crate) struct ProgramOutput {
    pub text: String,
    pub truncated: bool,
    pub state: ProgramTextState,
    pub producer: Handle,
    pub round: RoundId,
    pub updated_us: u64,
}

/// A due item the scheduler did not start. `at` is the instant at which the
/// host tries it again, or `None` when only a lane release can make it
/// admissible (a refusal for want of a concurrency or voice slot). A lane
/// refusal also remembers the admission release epoch: a release after it is
/// a new reason to offer the item, without any timer polling the quota slot.
#[derive(Clone, Copy, Debug)]
struct Deferred {
    handle: Handle,
    at: Option<u64>,
    refusal: Option<Refusal>,
    releases: u64,
    /// The effective configuration version the wait was recorded under. A
    /// newer version makes the wait stale: the new configuration is offered
    /// afresh instead of inheriting the old refusals and retry instant.
    version: u64,
}

/// Everything a host needs from the outside world.
pub struct HostDeps {
    /// The device adapter. The host never blocks on it.
    pub device: Arc<dyn Device>,
    /// Speech and on-screen output for effects the adapter cannot express.
    pub output: Arc<dyn OutputSink>,
    /// Model transport. `None` runs program Triggers only, with zero model RPM.
    pub model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    /// Event bus. Clones share the ring.
    pub bus: EventBus,
    /// Program revisions the host can dispatch to in process.
    pub programs: ProgramRegistry,
    /// Extra runners, for example the managed out-of-process runner.
    pub runners: Vec<Box<dyn ProgramRunner>>,
    /// Clock used by `Host::run` only.
    pub clock: Arc<dyn Clock>,
}

impl HostDeps {
    /// A host without a model, without extra runners and without speech or
    /// HUD output.
    pub fn new(device: Arc<dyn Device>) -> Self {
        Self {
            device,
            output: Arc::new(NullOutput),
            model: None,
            bus: EventBus::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: Arc::new(MonotonicClock::new()),
        }
    }
}

/// A background thread that drains the device and wakes the host.
///
/// The host never polls a device on its own thread while it sleeps, so
/// something has to notice a receipt. This thread does: while the host has
/// requests in flight it drains [`Device::poll`] into a queue and wakes the
/// loop; when nothing is in flight it **blocks on a channel** and does not
/// poll at all. It is device I/O, not kernel work, and it never touches the
/// kernel.
pub struct DevicePump {
    queue: Arc<Mutex<VecDeque<adapter::DeviceMessage>>>,
    /// Whether the host has requests in flight.
    active: Arc<AtomicBool>,
    kick: Option<std::sync::mpsc::Sender<()>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The device is also drained directly from the host's step while the pump
    /// is active. `poll_lock` serialises those drains with the pump thread so
    /// message order is the device's poll order (events before responses,
    /// ticket order), not whichever thread appended first.
    device: Option<Arc<dyn Device>>,
    poll_lock: Arc<Mutex<()>>,
    /// Host instant of the previous poll_device call. Direct drain is only a
    /// same-instant retry optimization; advancing steps keep the pump thread's
    /// existing cadence and ordering.
    last_poll_now: Mutex<Option<u64>>,
}

/// Hold the poll lock across both the device poll and the queue append. A
/// pump-thread poll and a host poll_now therefore never interleave their
/// batches: later device messages can never overtake an earlier poll's batch.
/// Returns the number of messages appended.
fn poll_device_into_queue(
    device: &dyn Device,
    poll_lock: &Mutex<()>,
    queue: &Mutex<VecDeque<adapter::DeviceMessage>>,
) -> usize {
    let _guard = poll_lock.lock().unwrap_or_else(PoisonError::into_inner);
    let messages = device.poll();
    let count = messages.len();
    if count > 0 {
        queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(messages);
    }
    count
}

impl DevicePump {
    /// Start the pump. `Err` when the thread cannot be created; the caller
    /// must not run a host that silently never drains its device.
    ///
    /// With requests in flight the thread polls at `interval`. With nothing in
    /// flight it **blocks on the kick channel** and wakes at `idle` at most:
    /// `adapter::Device` has no arrival notification, so an unsolicited
    /// message — an event, an `estop` — can only be noticed by a bounded
    /// poll. A kick from the host wakes it at once.
    pub fn start(
        device: Arc<dyn Device>,
        wake: StopHandle,
        interval: Duration,
        idle: Duration,
    ) -> std::io::Result<Self> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let active = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (kick, kicks) = std::sync::mpsc::channel::<()>();
        let poll_lock = Arc::new(Mutex::new(()));
        let thread_poll_lock = poll_lock.clone();
        let thread_device = device.clone();
        let thread_queue = queue.clone();
        let thread_active = active.clone();
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("hr-device-pump".to_owned())
            .spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    if !thread_active.load(Ordering::SeqCst) {
                        // Nothing in flight: block on the channel. A kick
                        // wakes it at once; the timeout is the bound that
                        // keeps an unsolicited device message from waiting
                        // forever.
                        match kicks.recv_timeout(idle) {
                            Ok(()) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    let polled = poll_device_into_queue(
                        thread_device.as_ref(),
                        &thread_poll_lock,
                        &thread_queue,
                    );
                    if polled > 0 { wake.wake(); }
                    if thread_active.load(Ordering::SeqCst) {
                        std::thread::sleep(interval);
                    }
                }
            })?;
        Ok(Self {
            queue,
            active,
            kick: Some(kick),
            stop,
            thread: Some(thread),
            device: Some(device),
            poll_lock,
            last_poll_now: Mutex::new(None),
        })
    }

    /// A pump whose thread could not be created. It never polls; the host that
    /// owns it is stopped at once.
    pub fn failed() -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::new())),
            active: Arc::new(AtomicBool::new(false)),
            kick: None,
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
            device: None,
            poll_lock: Arc::new(Mutex::new(())),
            last_poll_now: Mutex::new(None),
        }
    }

    /// Tell the pump whether the host has requests in flight. It polls only
    /// while `active` is true.
    pub fn set_active(&self, active: bool) {
        let was = self.active.swap(active, Ordering::SeqCst);
        if active && !was
            && let Some(kick) = &self.kick
        {
            let _ = kick.send(());
        }
    }

    /// Drain the device directly from the host scheduling thread while the
    /// pump is active and the host is stepping again at the same instant.
    /// Device::poll is non-blocking and safe from the host thread; serialising
    /// it with the pump thread keeps message order. This removes one timer
    /// interval of reply latency from the pre-roll wait loop (and only runs
    /// while the pump is active, so idle hosts still poll at the idle bound).
    /// Advancing steps keep the previous pump-thread cadence. Returns how many
    /// messages were queued.
    pub fn poll_now(&self, now: u64) -> usize {
        if !self.active.load(Ordering::SeqCst) {
            return 0;
        }
        {
            let mut last = self.last_poll_now.lock().unwrap_or_else(PoisonError::into_inner);
            let repeated = *last == Some(now);
            *last = Some(now);
            if !repeated {
                return 0;
            }
        }
        let Some(device) = &self.device else { return 0; };
        poll_device_into_queue(device.as_ref(), &self.poll_lock, &self.queue)
    }

    /// Everything the device produced since the last call.
    pub fn take(&self) -> Vec<adapter::DeviceMessage> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.drain(..).collect()
    }

    /// Stop the thread. A host that drops without shutting down stops it here.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(kick) = self.kick.take() {
            let _ = kick.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for DevicePump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Which live authorization source an archive ACL row was created for.
///
/// The archive ACL is a mirror, not the source of truth: the Harness
/// permission store decides who may read a Trigger. Every archive grant row
/// this host creates is attributed to exactly one source here, so revoking
/// one source (a dynamic `tg revoke` by one operator, a host root withdrawal)
/// removes the archive row only when no other source still justifies it.
#[cfg(feature = "sqlite")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveAclSource {
    /// The host's own-branch bootstrap for a statically registered model
    /// Trigger (Read + Edit on its current branch).
    OwnBranch { holder: Handle },
    /// The actual host root or delegated use grant. A separate management
    /// capability cannot stand in for this grant after revocation.
    Read(crate::contract::GrantId),
    PendingRevoke,
}

/// One archive grant row this host created, with its authorization source.
#[cfg(feature = "sqlite")]
#[derive(Debug, Clone)]
struct ArchiveAclEntry {
    source: ArchiveAclSource,
    /// Holder id as stored in the archive grant row.
    holder: String,
    /// Live target this entry was recorded for. `None` for a `PendingRevoke`
    /// entry restored from a durable revocation intent after a restart: the
    /// old handle table is gone, the grant id and holder are what matter.
    target: Option<Handle>,
    verb: crate::history::Verb,
    grant_id: i64,
    /// Branch root the SQL row was issued on. `None` only for legacy entries
    /// or durable revocation intents; lineage checks derive legacy rows from
    /// their exact live grant id, never from the current target head.
    branch: Option<i64>,
    /// Full identity fingerprint of the SQL row this entry attributed. A bare
    /// integer id is not identity: SQLite reuses a deleted highest id for a
    /// different successor grant. Legacy `None` entries are fail-closed.
    fingerprint: Option<crate::checkpoint::ArchiveGrantFingerprintCheckpoint>,
}

/// The resident host: one scheduler driver, one round table, one device bridge.
/// Where a Trigger's next prefix goes when `context.rewind_after` is set: the
/// prefix it started its commit cycle from (`anchor`), the prefix its next
/// round will start from (`cursor`), and how many commits have been made since
/// the anchor was established.
#[derive(Clone)]
struct RewindCursor {
    anchor: Arc<crate::prompt::CachePoint>,
    cursor: Arc<crate::prompt::CachePoint>,
    depth: u64,
}

/// Namespace that candidate identities produced from the single device
/// adapter belong to. Object numbers are reused across documents; the epoch
/// (scene generation) and this namespace separate instances.
pub const ADAPTER_CANDIDATE_NAMESPACE: u64 = 1;

/// Observable accounting of the production candidate feed. Every request,
/// accepted publish, rejection and invalidation leaves a value here and a
/// `candidate.*` event on the host bus.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CandidateFeedStats {
    pub requests: u64,
    pub answers: u64,
    pub published: u64,
    pub rejected: u64,
    pub invalidated: u64,
    /// Requests abandoned after timeout, scene change, revocation or disconnect.
    pub abandoned: u64,
    pub last_request_us: Option<u64>,
    pub last_answer_us: Option<u64>,
    /// Request send to reply arrival (fetch round trip), host microseconds.
    pub last_fetch_us: Option<u64>,
    pub last_publish_us: Option<u64>,
    /// Host monotonic sampling instant reported by the adapter.
    pub last_captured_us: Option<u64>,
    /// Snapshot age at publish (answer time minus capture time).
    pub last_age_us: Option<u64>,
    pub last_version: Option<u64>,
    pub last_count: usize,
    pub last_epoch: Option<u64>,
    pub last_revision: Option<u64>,
    pub last_dpr: Option<f64>,
    pub last_roi: Option<adapter::Rect>,
    pub last_request: Option<u64>,
    pub last_reject_code: Option<&'static str>,
    pub last_reject: Option<String>,
    pub last_invalidated: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateSceneKey {
    generation: u64,
    epoch: u64,
    revision: u64,
    url: Option<String>,
    viewport: Option<(u32, u32, u64)>,
}

impl CandidateSceneKey {
    fn of(scene: &SceneState) -> Self {
        Self {
            generation: scene.generation,
            epoch: scene.epoch,
            revision: scene.revision,
            url: scene.url.clone(),
            viewport: scene.viewport.map(|v| (v.w, v.h, v.dpr.to_bits())),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingCandidateRequest {
    ticket: adapter::Ticket,
    request: u64,
    epoch: u64,
    revision: u64,
    generation: u64,
    viewport: adapter::Viewport,
    /// The actual CSS rectangle the request asks the adapter to list.
    roi: adapter::Rect,
    issued_us: u64,
    issuer: Option<Handle>,
}

#[derive(Debug, Default)]
struct CandidateFeed {
    next_due_us: u64,
    pending: Option<PendingCandidateRequest>,
    request_seq: u64,
    last_scene_key: Option<CandidateSceneKey>,
    /// First host step at which the enabled candidate feed had no snapshot.
    /// While this is set (and shorter than the bounded warm-up grace), overdue
    /// periodic LLM triggers are held instead of being consumed without any
    /// observation. Cleared when a snapshot is published or the feed stops
    /// being eligible; bootstrap latency (host construction/adapter startup)
    /// can therefore never make the first model round race the first listing.
    cold_start_since_us: Option<u64>,
    /// Recently abandoned candidate tickets (bounded). A late Failed reply for
    /// one of them is recorded as candidate late_failure instead of leaking
    /// into the pre-roll capture failure path. A late success is already
    /// recorded by ingest_candidates as late_observation.
    forgotten_tickets: Vec<adapter::Ticket>,
    stats: CandidateFeedStats,
}

/// One outstanding change poll, with no retained principal or result text.
/// A new generation or a hot edit must start at its own visibility boundary.
#[cfg(feature = "sqlite")]
#[derive(Default)]
struct SqlChangeWait {
    read: Option<Box<crate::archive_host::ContextRead>>,
    configs: HashMap<Handle, std::sync::Weak<crate::contract::TriggerConfig>>,
}

/// The effective admission-budget declaration of one Trigger. Only a real
/// change of these three leaves may touch a temporary raise; unrelated edits
/// and parked (not yet effective) replacements must leave it untouched.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BudgetFields {
    rpm_class: RpmClass,
    burst: Option<u32>,
    burst_ttl_ms: Option<u64>,
}

/// What this host last reconciled for a handle against the admission.
/// `anchor` is the original instant the current raise was granted; TTL edits
/// measure from it, not from the edit instant. `None` means no raise has been
/// granted on this admission yet (for example after checkpoint recovery).
#[derive(Clone, Copy)]
struct AppliedBudget {
    fields: BudgetFields,
    anchor: Option<u64>,
}

pub struct Host {
    config: HostConfig,
    harness: Harness,
    /// The last effective budget declaration this host actually reconciled per
    /// live handle, with the original grant anchor of any active raise. Host
    /// state only: admission is the authority for whether the grant is live.
    budget_applied: HashMap<Handle, AppliedBudget>,
    /// Shared context archive (SQL text, Keep/Delete/Edit, commit history).
    #[cfg(feature = "sqlite")]
    archive: crate::archive_host::ArchiveHost,
    /// Model rounds deferred until the archive writer has caught up.
    #[cfg(feature = "sqlite")]
    archive_waiting: Vec<(RoundId, u64)>,
    /// Last branch root each Trigger was granted its own-branch read/edit on.
    #[cfg(feature = "sqlite")]
    archive_grants: HashMap<Handle, i64>,
    /// Statically registered Triggers for which the host owns the initial
    /// archive branch. Dynamic anchors (including read-only node anchors) do
    /// not receive automatic Edit grants on the source branch.
    #[cfg(feature = "sqlite")]
    archive_owned: HashSet<Handle>,
    /// Last recipe-point node for which a dynamic (model-created) Trigger was
    /// given node-level read access to the context it authored. Kept separate
    /// from archive_owned so dynamic triggers stay read-only on inherited
    /// branches while their own continuation remains readable.
    #[cfg(feature = "sqlite")]
    archive_prefix_reads: HashSet<(Handle, i64)>,
    /// Archive ACL rows created by this host and their live authorization
    /// source (own-branch bootstrap, root grants, dynamic `tg grant read`).
    #[cfg(feature = "sqlite")]
    archive_acl: Vec<ArchiveAclEntry>,
    /// Bumped whenever a read authorization is lost. SQL change-signal
    /// payloads carry the value they were emitted at; a queued signal whose
    /// epoch is stale has its derived row text redacted before assembly.
    #[cfg(feature = "sqlite")]
    archive_acl_epoch: u64,
    /// The last compaction plan a budget-triggered assembly reported for a
    /// Trigger (W6.7). Publicly readable through `Host::compaction_plan`.
    #[cfg(feature = "sqlite")]
    compaction_plans: HashMap<Handle, crate::budget::CompactionPlan>,
    /// Triggers the trusted host authorized to execute such a plan as new
    /// archive edit nodes (`Host::authorize_compaction`).
    #[cfg(feature = "sqlite")]
    compaction_authorized: HashSet<Handle>,
    /// Last host instant the loop tried to restart a failed writer.
    #[cfg(feature = "sqlite")]
    archive_last_recovery: u64,
    /// SQL change detector over every `sql:` input block and its signal sequence.
    #[cfg(feature = "sqlite")]
    sql_changes: crate::sql_source::ChangeDetector,
    #[cfg(feature = "sqlite")]
    sql_change_wait: SqlChangeWait,
    #[cfg(feature = "sqlite")]
    sql_signal_seq: u64,
    rounds: RoundTable,
    scene: SceneState,
    bridge: DeviceBridge,
    preroll: PreRoll,
    bus: EventBus,
    /// Bounded, pre-redacted provenance index; Some only with the explicit
    /// audit.query_enabled opt-in. Populated synchronously by a bus observer.
    audit_index: Option<Arc<Mutex<audit_index::AuditIndex>>>,
    audit_journal: Option<audit_journal::DurableAuditJournal>,
    clock: Arc<dyn Clock>,
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    programs: ProgramRegistry,
    runners: Vec<Box<dyn ProgramRunner>>,
    frames: Arc<FrameStore>,
    tools: ToolState,
    /// Last observation shared with host-installed declarative guard callbacks.
    guard_runtime: Arc<guards::GuardRuntime>,
    /// Host-driven production candidate feed (adapter `candidates` replies).
    candidate_feed: CandidateFeed,
    /// Adapter-view producer for `track` (capture -> decode -> publish_view -> bind_track).
    vision: vision_feed::VisionFeed,
    /// Host-published tracking/prediction algorithms (P04). Default: the two
    /// builtin methods only; trusted factories come from host Rust, never JSON.
    pub(crate) tracking: tracking::AlgorithmRegistry,
    /// Change-driven local watcher (P07/G-18): bounded raw captures -> pure
    /// change detector -> FrameChange / anchor rounds.
    change_watch: change_watch::ChangeWatch,
    pump: DevicePump,
    stop: StopHandle,
    estopped: Option<String>,
    now: u64,
    /// The instant of the previous Host::step call. A same-instant retry is
    /// the pre-roll wait loop shape; reply-driven fast finish is limited to it.
    last_step_now: Option<u64>,
    /// Whether the current step is a same-instant retry of the previous one.
    retry_same_instant: bool,
    /// Lowerable but hard-capped wall budget for Round117 fresh-reply readiness.
    preroll_reply_readiness_budget: Duration,
    /// Program rounds queued in a lane, as `(program, round, event, function)`.
    queued: Vec<(u64, RoundId, u64, String)>,
    /// Invocations a full lane refused, as `(invocation, round, attempts, next
    /// attempt at)`.
    retry: Vec<(Invocation, RoundId, u32, u64)>,
    /// Items the scheduler refused although they are due and can start: an
    /// admission refusal, whose penalty is the instant admission can admit
    /// again, or a refusal the host cannot explain, which gets the same
    /// bounded backoff.
    deferred: Vec<Deferred>,
    /// Rounds whose configuration asked for an exclusive program instance.
    exclusive_pending: Vec<RoundId>,
    next_event: u64,
    /// Model rounds the scheduler started.
    model_rounds: u64,
    /// Model requests the host sent. Zero with no model configured.
    model_requests: u64,
    /// Model rounds in flight, driven by `host::llm` (T05).
    llm_rounds: Vec<ModelRound>,
    /// Staged latency buckets of the model rounds (T05).
    latency: crate::timing::TimelineStore,
    /// Per-round latency window `collect_stream` writes (T05).
    window: crate::timing::Window,
    /// Capture blocks prepared for upcoming rounds (T05 reads; pre-roll fills).
    /// Legacy compatibility pool: retained for the old `prepared_mut` API,
    /// but no round or registration reads it any more.
    prepared: assembly::PreparedInputs,
    /// Bounded reuse of immutable materialized prepared-image/text commit suffixes
    /// (no mutable history access is shared; see host::assembly::CommitSuffixCache).
    suffix_cache: assembly::CommitSuffixCache,
    /// Trusted embedding staging bound to one Trigger incarnation and its
    /// current configuration version. Key = (kernel, slot, generation, version).
    staged: HashMap<(Handle, u64), assembly::PreparedInputs>,
    /// Host-only evidence provenance of image URLs actually used by an
    /// assembled request. Committed history keeps the URL; the index restores
    /// its original captured_us/deadline so a later round using that history
    /// frame cannot treat it as freshly observed. The oldest stamp wins.
    image_evidence: HashMap<ImageEvidenceKey, ImageEvidenceStamp>,
    /// Bounded latest Program output, by `program:<id>.<function>` source.
    program_output: HashMap<String, ProgramOutput>,
    /// The timer deadline every live instance was due at when the scheduler
    /// last ran. A round the scheduler starts in that pass was emitted for
    /// that deadline, which is the instant pre-roll prepared its blocks for.
    due: HashMap<Handle, u64>,
    /// Encodes for a request URL made on the host thread. A round that takes
    /// a ready block makes none.
    image_url_calls: AtomicUsize,
    /// The instant each handle started waiting for admission: its due instant,
    /// or the first refusal for an item that is queued rather than due. A
    /// handle that is no longer waiting is dropped.
    waiting_since: HashMap<Handle, u64>,
    /// Published macro versions, version-pinned grants and invocations.
    macro_runner: crate::macros::MacroRunner,
    /// Model-round macro invocations the host is driving.
    macro_invocations: Vec<macro_host::MacroInvocation>,
    /// Characters the host has bound to macro versions per Trigger.
    macro_bindings: HashMap<Handle, Vec<macro_host::MacroBinding>>,
    /// Last macro outcome (returned, failed, cancelled or refused) observed
    /// for each calling Trigger. The same object is emitted in `macro.finished`
    /// or `macro.refused`; it lets the panel or an embedding host read the
    /// latest result of a direct macro target without replaying events.
    macro_results: HashMap<Handle, Value>,
    /// Model requests a macro's explicit model step made.
    macro_model_requests: u64,
    /// This Host's accepted model-stream payload ledger: the normal pool
    /// (bounded by llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES), the macro pool
    /// (bounded by macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES) and their total
    /// boundary (payload_budget::HOST_ACCEPTED_PAYLOAD_MAX_BYTES). Ordinary
    /// streams charge/release the normal pool in ChannelSource/pump; macro
    /// model steps charge the macro pool at poll and release on dispose.
    payload_budget: Arc<payload_budget::HostAcceptedPayloadBudget>,
    /// Host ACL data scopes of calling Triggers, intersected with a macro's
    /// declared data scope before every step. No entry means the host has no
    /// caller-side restriction for that Trigger.
    caller_scopes: HashMap<Handle, crate::macros::DataScope>,
    /// Core model tools whose handler an optional subsystem registered. They
    /// are offered on top of the baseline handlers; a capability without a
    /// handler is never offered and stays refused by its parser/intent.
    enabled_core_tools: BTreeSet<String>,
    /// Set by a macro step immediately before dispatching the child turn it
    /// spawned; `begin_round` consumes it so the child's `round.started`
    /// carries its parent, root round, invocation and step.
    pending_round_origin: Option<RoundOriginHint>,
    /// `context.rewind_after` bookkeeping: the anchor a Trigger's following
    /// branch returns to after the configured number of commits, and how far
    /// it has followed since. A prefix rebased outside a commit restarts it.
    rewind: HashMap<Handle, RewindCursor>,
    /// Active-view reservations and pure-observation streaks (G-17/G-20).
    views: view::ViewStore,
    /// Bounded local voice Query queue, partial merge and utterance dedupe.
    voice_state: crate::voice::VoiceState,
    /// Cross-thread trusted local sidecar mailbox and atomic Stop latch.
    voice_shared: Arc<VoiceControlShared>,
    /// Voice-origin rounds that an authenticated Redirect may still cancel.
    voice_rounds: HashMap<u64, RoundId>,
    /// Last admission retry bookkeeping for pending voice Queries.
    voice_retry: Option<VoiceRetry>,
    /// Voice payload consumed by dispatch_turn for the next voice-origin round.
    pending_voice_payload: Option<crate::voice::VoicePayload>,
    /// Some(path) only when checkpoint.mode=durable; owns the exclusive lock.
    checkpoint: Option<crate::checkpoint::CheckpointStore>,
    /// Last startup RecoveryReport, if this Host opened an existing checkpoint.
    recovery: Option<recovery::RecoveryReport>,
    /// Once a checkpoint write fails this Host fail-stops and never retries.
    checkpoint_failed: bool,
    /// Digest of the last accepted checkpoint's dynamic state for idle skip.
    checkpoint_last_state: Option<String>,
    /// Monotonic id of the current/next pre-step write-ahead barrier.
    checkpoint_step_seq: u64,
    /// Granular write-ahead descriptors persisted before external dispatch
    /// (model request, macro invocation/model step, program worker, device).
    /// Retained until settlement; checkpoint snapshots prune descriptors whose
    /// underlying work is no longer pending and suppress coarse duplicates.
    checkpoint_dispatches: Vec<crate::checkpoint::PendingItem>,
}

impl Host {
    pub fn new(config: HostConfig, deps: HostDeps) -> Self {
        Self::try_new(config, deps).unwrap_or_else(|error| panic!("host startup failed: {error}"))
    }

    /// Construct a host and report configuration failures explicitly: an
    /// `archive.path` that cannot be opened, an archive that cannot attach to
    /// the Harness, or a SQL program registration refusal. `Host::new` keeps
    /// the infallible convenience signature for tests and panics with this
    /// same message; the production binary uses this checked constructor.
    pub fn try_new(config: HostConfig, deps: HostDeps) -> Result<Self, String> {
        #[cfg(not(feature = "sqlite"))]
        config.standalone_archive_check().map_err(|e| format!("{}: {}", e.path, e.message))?;
        // Checkpoint ownership is acquired before any other durable resource is
        // opened, so a second Host on the same path is refused immediately. Off
        // mode never touches the filesystem here.
        let checkpoint_path = config.checkpoint_startup_path()?;
        let mut checkpoint_store = match checkpoint_path {
            Some(path) => Some(crate::checkpoint::CheckpointStore::open(&path).map_err(|e| e.to_string())?),
            None => None,
        };
        let loaded_checkpoint = match checkpoint_store.as_ref() {
            Some(store) => store.load().map_err(|e| e.to_string())?,
            None => None,
        };
        if let (Some(store), Some(envelope)) = (checkpoint_store.as_mut(), &loaded_checkpoint) {
            // Continue the revision sequence from the recovered record so the next
            // save is strictly newer and cannot be mistaken for a stale/duplicate version.
            store.set_revision(envelope.payload.revision);
        }
        if let Some(envelope) = &loaded_checkpoint {
            let saved = &envelope.payload.archive;
            if saved.present && saved.path.as_deref().is_some_and(|p| !std::path::Path::new(p).exists()) {
                return Err(format!("{}: archive recorded by checkpoint is missing", crate::checkpoint::CheckpointError::ArchiveMismatch("missing archive".to_owned())));
            }
            let current = config.archive.path.as_deref().map(str::trim).filter(|p| !p.is_empty());
            match (saved.path.as_deref(), current) {
                (Some(old), Some(now)) if recovery::normalized_path(old) == recovery::normalized_path(now) => {}
                (None, None) => {}
                _ => return Err(format!("{}: checkpoint archive path does not match configuration", crate::checkpoint::CheckpointError::ArchiveMismatch("path".to_owned()))),
            }
        }
        let kernel = match config.concurrency.admission {
            Some(limits) => Kernel::with_limits(config.concurrency.slots, limits.into())
                .unwrap_or_else(|| Kernel::new(config.concurrency.slots)),
            None => Kernel::new(config.concurrency.slots),
        };
        let mut kernel = kernel;
        kernel.set_receipt_limit(config.concurrency.receipt_limit);
        // The host's own action catalog. A Trigger still declares what it
        // allows (`input.tools.tail`), and the kernel accepts no action the
        // recipe does not offer; the catalog only makes the entries
        // addressable. Every official path builds its host here, so no caller
        // has to remember this step.
        assembly::install_action_tools(&mut kernel);
        // Static symbol mappings from the host configuration are installed
        // before any Trigger can be registered, so a Symbols Trigger resolves
        // them through the same catalog path as built-in actions.
        for symbol in &config.symbols {
            let Some(action) = serde_json::from_value::<crate::tools::Action>(symbol.action.clone()).ok() else {
                continue;
            };
            let Some(code) = symbol.code.chars().next().filter(|c| c.is_ascii_alphanumeric()) else {
                continue;
            };
            let label = if symbol.label.is_empty() {
                symbol.name.clone()
            } else {
                symbol.label.clone()
            };
            kernel.define_tool(
                symbol.name.clone(),
                crate::prompt::Offer::Symbol { code, action, label },
            );
        }
        let bridge = DeviceBridge::new(
            deps.device.clone(),
            config.device.clone(),
            config.security.policy.clone(),
            deps.output.clone(),
        );
        let frames = Arc::new(FrameStore::new());
        let stop = StopHandle::new();
        let preroll = PreRoll::new(config.clone(), frames.clone(), Some(stop.clone()));
        // The tool programs only exist when they can also be bound to a
        // Trigger: a host with fewer than three slots runs without them.
        let tools_enabled = config.tools.enabled && config.concurrency.slots >= 3;
        let mut registry = deps.programs.clone();
        if tools_enabled {
            for spec in tools::registry().ids() {
                if let Some(spec) = tools::registry().get(spec) {
                    registry.install(spec.clone());
                }
            }
        }
        let mut runners: Vec<Box<dyn ProgramRunner>> = Vec::new();
        runners.push(Box::new(InProcRunner::new(
            &registry,
            frames.clone(),
            config.programs.pool_long_workers,
        )));
        runners.extend(deps.runners);
        // A caller that did not size its bus gets the configured capacity.
        let bus = if deps.bus.capacity() == crate::obs::DEFAULT_CAPACITY
            && config.observability.bus_capacity != crate::obs::DEFAULT_CAPACITY
        {
            EventBus::new(config.observability.bus_capacity)
        } else {
            deps.bus
        };
        // Provenance audit is explicit opt-in. The observer runs synchronously
        // under the bus emission and records only the pre-redacted projection;
        // when disabled no observer is installed and no audit memory is kept.
        // Optional durable audit journal: opened and fully hash-chain validated
        // fail-closed before any observer is installed; default path None keeps
        // host behavior and I/O unchanged. Only the already-redacted AuditRecord
        // projection is written, never raw ObsEvent fields.
        let audit_journal = match config.audit.journal.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => Some(audit_journal::DurableAuditJournal::open(std::path::Path::new(path), config.audit.journal.max_bytes, config.audit.journal.fsync_each_record)?),
            None => None,
        };
        let audit_index = if config.audit.query_enabled {
            Some(Arc::new(Mutex::new(audit_index::AuditIndex::new(config.audit.capacity))))
        } else {
            None
        };
        if audit_index.is_some() || audit_journal.is_some() {
            let tap = audit_index.as_ref().map(Arc::clone);
            let journal = audit_journal.clone();
            bus.add_observer(crate::obs::bus::EventObserver::new(move |event| {
                if let Some(index) = &tap {
                    index.lock().unwrap_or_else(PoisonError::into_inner).record(event);
                }
                if let Some(journal) = &journal {
                    journal.append(event);
                }
            }));
        }
        let mut pump_failed = None;
        let pump = match DevicePump::start(
            deps.device.clone(),
            stop.clone(),
            Duration::from_micros(config.device.wake_poll_us.max(1)),
            Duration::from_micros(config.device.idle_poll_us.max(1)),
        ) {
            Ok(pump) => pump,
            Err(error) => {
                // A host that cannot drain its device must not run silently:
                // it stops at once and says why.
                pump_failed = Some(format!("device pump thread failed: {error}"));
                DevicePump::failed()
            }
        };
        // The latency window and its buckets keep the configured sample count.
        let samples = config.observability.latency_samples.max(1);
        let mut harness = Harness::new(kernel);
        #[cfg(feature = "sqlite")]
        let mut archive = {
            // The real host owns one archive shared with the Harness (node
            // anchors) and every round. Program definitions from `sql_programs`
            // are validated during config resolution and registered before any
            // Trigger exists.
            // The archive mode is an explicit contract: `ephemeral` (the
            // default without a path) is a host-private temporary FILE in the
            // process temp directory, not memory; `memory` is refused; a path
            // selects the durable file. `HostConfig::check` already rejects
            // bad combinations; the same resolution runs here so `Host::new`
            // cannot silently open the wrong backing store either.
            let mode = config.archive.resolved_mode().map_err(|(_, why)| {
                format!("archive.mode: {why}")
            })?;
            let opened = match mode {
                crate::host::config::ArchiveMode::Durable => {
                    let path = config
                        .archive
                        .path
                        .as_deref()
                        .map(str::trim)
                        .filter(|path| !path.is_empty())
                        .unwrap_or_default();
                    crate::archive_host::ArchiveHost::open(path)
                }
                crate::host::config::ArchiveMode::Ephemeral => {
                    crate::archive_host::ArchiveHost::ephemeral()
                }
                crate::host::config::ArchiveMode::Memory => {
                    return Err("archive.mode: `memory` is not available to the resident host".to_owned());
                }
            };
            let opened = opened.map_err(|error| {
                format!(
                    "archive.path `{}` cannot be opened: {error}",
                    config.archive.path.as_deref().unwrap_or("<ephemeral temporary file>")
                )
            })?;
            let archive = opened;
            if archive.is_wired() {
                archive
                    .attach_harness(&mut harness)
                    .map_err(|error| format!("the archive cannot attach to the Harness: {error}"))?;
            }
            archive
        };
        // The change detector owns its own SqlSource with the same Programs;
        // the archive and the detector each evaluate subscriptions under the
        // caller's principal and ACL, so no second data tree exists.
        #[cfg(feature = "sqlite")]
        let sql_changes = {
            let mut detector = crate::sql_source::ChangeDetector::new(crate::sql_source::SqlSource::new(|_| None));
            for (name, draft) in &config.sql_programs.programs {
                let built = crate::sql_source::Program::new(&draft.query)
                    .and_then(|p| {
                        p.with_bindings(&draft.bindings.iter().map(String::as_str).collect::<Vec<_>>())
                    })
                    .and_then(|p| match &draft.nodes {
                        Some(nodes) => p.over_nodes(nodes),
                        None => Ok(p),
                    });
                let program = built.map_err(|error| {
                    format!("sql program `{name}` cannot be built: {error}")
                })?;
                detector
                    .source_mut()
                    .register(name, program.clone())
                    .map_err(|error| format!("sql program `{name}` cannot be registered: {error:?}"))?;
                archive
                    .register(name, program)
                    .map_err(|error| format!("sql program `{name}` cannot be registered in the archive: {error:?}"))?;
            }
            detector
        };
        let voice_max_pending = config.voice.max_pending;
        let voice_max_utterance_bytes = config.voice.max_utterance_bytes;
        let voice_wake = stop.clone();
        let tracking = tracking::AlgorithmRegistry::from_config(&config.tracking);
        let mut host = Self {
            config,
            harness,
            budget_applied: HashMap::new(),
            #[cfg(feature = "sqlite")]
            archive,
            #[cfg(feature = "sqlite")]
            archive_waiting: Vec::new(),
            #[cfg(feature = "sqlite")]
            archive_grants: HashMap::new(),
            #[cfg(feature = "sqlite")]
            archive_owned: HashSet::new(),
            #[cfg(feature = "sqlite")]
            archive_prefix_reads: HashSet::new(),
            #[cfg(feature = "sqlite")]
            archive_acl: Vec::new(),
            #[cfg(feature = "sqlite")]
            archive_acl_epoch: 0,
            #[cfg(feature = "sqlite")]
            compaction_plans: HashMap::new(),
            #[cfg(feature = "sqlite")]
            compaction_authorized: HashSet::new(),
            #[cfg(feature = "sqlite")]
            archive_last_recovery: 0,
            #[cfg(feature = "sqlite")]
            sql_changes,
            #[cfg(feature = "sqlite")]
            sql_change_wait: SqlChangeWait::default(),
            #[cfg(feature = "sqlite")]
            sql_signal_seq: 0,
            rounds: RoundTable::new(),
            scene: SceneState::new(),
            bridge,
            preroll,
            bus,
            audit_index,
            audit_journal,
            clock: deps.clock,
            model: deps.model,
            programs: registry.clone(),
            runners,
            frames,
            tools: ToolState::new(),
            guard_runtime: Arc::new(guards::GuardRuntime::new()),
            candidate_feed: CandidateFeed::default(),
            vision: vision_feed::VisionFeed::default(),
            tracking,
            change_watch: change_watch::ChangeWatch::default(),
            pump,
            stop,
            estopped: None,
            now: 0,
            last_step_now: None,
            retry_same_instant: false,
            preroll_reply_readiness_budget: crate::host::preroll::REPLY_READINESS_WALL_BUDGET,
            queued: Vec::new(),
            retry: Vec::new(),
            deferred: Vec::new(),
            exclusive_pending: Vec::new(),
            next_event: 0,
            model_rounds: 0,
            model_requests: 0,
            llm_rounds: Vec::new(),
            latency: crate::timing::TimelineStore::new(crate::timing::LatencyConfig {
                capacity: samples,
                ..crate::timing::LatencyConfig::default()
            }),
            window: crate::timing::Window::new(samples),
            prepared: assembly::PreparedInputs::new(),
            suffix_cache: assembly::CommitSuffixCache::default(),
            staged: HashMap::new(),
            image_evidence: HashMap::new(),
            program_output: HashMap::new(),
            due: HashMap::new(),
            image_url_calls: AtomicUsize::new(0),
            waiting_since: HashMap::new(),
            macro_runner: crate::macros::MacroRunner::new(),
            macro_invocations: Vec::new(),
            macro_bindings: HashMap::new(),
            macro_results: HashMap::new(),
            macro_model_requests: 0,
            payload_budget: Arc::new(payload_budget::HostAcceptedPayloadBudget::new()),
            caller_scopes: HashMap::new(),
            enabled_core_tools: BTreeSet::new(),
            pending_round_origin: None,
            rewind: HashMap::new(),
            views: view::ViewStore::default(),
            voice_state: crate::voice::VoiceState::new(voice_max_pending, voice_max_utterance_bytes),
            voice_shared: Arc::new(VoiceControlShared::new(voice_wake)),
            voice_rounds: HashMap::new(),
            voice_retry: None,
            pending_voice_payload: None,
            checkpoint: checkpoint_store, recovery: None, checkpoint_failed: false, checkpoint_last_state: None, checkpoint_step_seq: 0,
            checkpoint_dispatches: Vec::new(),
        };
        // The archive writer wakes this host's idle loop after a committed
        // batch (and when it stops), so SQL change polling does not wait for
        // the hr-host 1 s IDLE_RECHECK fallback or a 1 ms poll. The notifier is
        // the host's own StopHandle::wake, the same one transports use.
        #[cfg(feature = "sqlite")]
        {
            let stop = host.stop_handle();
            host.archive
                .set_wake_notifier(Some(Arc::new(move || stop.wake())));
        }
        // Restore durable read-revocation intents before any Trigger exists:
        // a DELETE that failed before a crash or a restart must stay
        // fail-closed instead of letting the persisted grants row resurrect
        // the revoked archived body. Reclaiming rows that became deletable
        // again happens here and, for the rest, in every reconciliation.
        #[cfg(feature = "sqlite")]
        if let Err(error) = host.recover_archive_read_revokes() {
            return Err(format!("pending archive read revocations cannot be recovered: {error}"));
        }
        // W6 wires archive-backed Edit and SQL handlers whenever a shared
        // archive exists. Declare them before `program::install`/registration
        // so initial model menus and the kernel core-tool filter agree.
        #[cfg(feature = "sqlite")]
        if host.archive.is_wired() {
            host.enable_core_tools(["edit", "sql"]);
        }
        // Provenance is opt-in, Functions-only and never offered to Ring 2.
        // Ring 0/1 still need the core menu and per-target read permissions.
        if host.config.audit.query_enabled {
            host.enable_core_tools(["trace"]);
        }
        // The unified host installed the real macro handler in `macro_host`:
        // its two model entries are available from startup. Per-Trigger menus
        // decide whether `define` / `macro` is offered (Ring, protocol and a
        // live use grant); this only declares the installed capabilities.
        host.enable_core_tools(["define", "macro"]);
        program::install(&mut host, &registry);
        // A checkpoint already contains the restored tool Triggers (slots, handles,
        // recipes and owned archive prefixes), so do not allocate duplicate static
        // tool slots on a recovering Host. Fresh Hosts install them as before.
        if tools_enabled && loaded_checkpoint.is_none() {
            host.install_tool_triggers();
        }
        let names = Arc::new(assembly::core_tool_names(&host));
        host.harness.kernel_mut().set_core_filter(Some(names));
        if let Some(store) = host.checkpoint.as_ref() {
            host.bridge.begin_receipts(store.revision().checked_add(1)
                .ok_or("checkpoint revision exhausted")?);
        }
        if let Some(envelope) = loaded_checkpoint {
            recovery::restore_on_start(&mut host, envelope)?;
            host.seed_restored_budgets();
        }
        // The first observation of the scene is the one request a host makes
        // before it has any work; nothing else polls the device.
        host.bridge.request_scene(host.config.clock.start_us);
        if let Some(reason) = pump_failed {
            host.estop(&reason);
        }
        Ok(host)
    }

    /// Register the two signal-sourced tool Triggers and bind their handles.
    ///
    /// Both subscribe with the **empty** signal name: the kernel lets a
    /// handle-addressed call — the one that carries arguments, a reply and the
    /// authenticated sender — reach a signal instance whose name is empty or
    /// `*` (`triggers::matches_unnamed`), and an empty name is *not* a
    /// wildcard for named broadcasts (`matches_name` only treats `*` as one).
    /// So a tool is reachable by a call from `signal_tool` and by no named
    /// signal at all.
    fn install_tool_triggers(&mut self) {
        let slots = self.config.concurrency.slots;
        let any_slot = self.config.tools.any_slot.unwrap_or(slots - 2);
        let track_slot = self.config.tools.track_slot.unwrap_or(slots - 1);
        for (name, program, slot) in [
            (tools::ANY_SIGNAL, tools::ANY_PROGRAM, any_slot),
            (tools::TRACK_SIGNAL, tools::TRACK_PROGRAM, track_slot),
        ] {
            // The contract rejects an empty signal name (`source.signal.name.format`),
            // so `*` is the only name a handle-addressed call can reach. The
            // named-signal reach it also allows is closed in `dispatch_turn`.
            let config = tool_trigger_config(program, "click", "*");
            match self.register(slot, Ring::System, crate::Rights::ALL, Arc::new(config), self.now) {
                Ok(handle) => self.bind_tool_handle(name, handle),
                Err(error) => {
                    // A tool Trigger that cannot be bound leaves the tool
                    // unreachable; say so instead of failing silently.
                    self.bus.emit(
                        self.now,
                        EventKind::ProgramCancelled,
                        None,
                        None,
                        json!({"program": program, "reason": format!("tool trigger refused: {error:?}")}),
                    );
                    continue;
                }
            }
        }
    }

    /// Bind a name to a tool Trigger handle.
    pub fn bind_tool_handle(&mut self, name: &str, handle: Handle) {
        self.tools.handles.insert(name.to_owned(), handle);
    }

    /// The Trigger handle bound to a tool name.
    pub fn tool_handle(&self, name: &str) -> Option<Handle> {
        self.tools.handles.get(name).copied()
    }

    /// Declare core model tools whose host handler is wired for this host.
    /// Call it after the subsystem is installed and before triggers register:
    /// the initial prefix of a model instance is built from the capabilities
    /// available then. Returns how many names were newly added.
    pub fn enable_core_tools<I, S>(&mut self, names: I) -> usize
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut added = 0;
        for name in names {
            let name = name.as_ref();
            if crate::host::assembly::core_tools()
                .iter()
                .any(|tool| tool["name"] == name)
                && self.enabled_core_tools.insert(name.to_owned())
            {
                added += 1;
            }
        }
        let names = Arc::new(assembly::core_tool_names(self));
        self.harness.kernel_mut().set_core_filter(Some(names));
        added
    }

    /// Core tools an optional subsystem declared for this host.
    pub fn enabled_core_tools(&self) -> &BTreeSet<String> {
        &self.enabled_core_tools
    }

    /// The state the tool programs read.
    pub fn tools(&self) -> &ToolState {
        &self.tools
    }

    pub fn tools_mut(&mut self) -> &mut ToolState {
        &mut self.tools
    }

    /// Accounting of the production candidate feed.
    pub fn candidate_stats(&self) -> &CandidateFeedStats {
        &self.candidate_feed.stats
    }

    /// How long a candidate snapshot may be used at reservation. The tool
    /// programs read this: with the production feed enabled the configured
    /// `tools.candidates.max_age_ms` applies; otherwise the historical 2 s age.
    pub fn candidate_max_age_us(&self) -> u64 {
        if self.config.tools.candidates.enabled && self.config.tools.enabled {
            self.config.tools.candidates.max_age_ms.saturating_mul(1_000)
        } else {
            2_000_000
        }
    }

    /// Send a payload to a tool Trigger on behalf of a caller round. The
    /// caller must hold `signal`; `view` and `hid` are checked by the tool
    /// program itself against the kernel-authenticated sender of the call.
    /// The host grants the call and dispatches the tool round. Returns the
    /// round and the reply channel, or `None` when the call was refused.
    pub fn signal_tool(
        &mut self,
        name: &str,
        caller: &Turn,
        payload: serde_json::Value,
        now: u64,
    ) -> Option<(RoundId, crate::signals::Reply)> {
        let handle = self.tool_handle(name)?;
        let source = caller.source();
        if !self.harness.kernel().permits(source, crate::Rights::SIGNAL) {
            self.bus.emit(
                now,
                EventKind::ProgramCancelled,
                Some(source),
                None,
                json!({"tool": name, "reason": "the caller lacks signal"}),
            );
            return None;
        }
        let target = self.harness.kernel().target(handle)?;
        self.harness.kernel_mut().set_call_grant(source, target, true);
        let model = self.model_configured();
        let (child, reply) = self.harness.kernel_mut().call(
            caller,
            handle,
            crate::signals::CallArgs::from(payload),
            now,
            |_from, _to| true,
            || model,
        )?;
        let round = self.dispatch_turn(child, None, now);
        self.drive(now);
        Some((round, reply))
    }

    /// Record the host's decision on a settled any-click tool stream. Only a
    /// stream that actually registered a pending any-click receipt is handled:
    /// every other `HostResult::Stream` producer (the track tool, kernel
    /// builtins) has its own commit/receipt path and is left untouched. For a
    /// pending any stream the ledger's disposition decides what happened:
    /// successful settlements are silent here (the ledger is the record),
    /// while a receipt that did not land in the current ledger is reported
    /// instead of being treated as settled.
    pub(crate) fn settle_tool_stream(&mut self, stream: Stream, status: crate::tools::Status, now: u64) {
        if !self.tools.has_pending_any(stream) {
            return;
        }
        let uncertain = self
            .rounds
            .by_stream(stream)
            .and_then(|id| self.rounds.get(id))
            .is_some_and(|round| round.ledger.uncertain > 0);
        let settlement = self.tools.settle_any(stream, status, uncertain, now);
        if !matches!(
            settlement,
            Some(crate::targets::Disposition::Consumed)
                | Some(crate::targets::Disposition::Released)
                | Some(crate::targets::Disposition::Quarantined)
        ) {
            let disposition = settlement
                .map(|disposition| format!("{disposition:?}"))
                .unwrap_or_else(|| "NoPendingReceipt".to_owned());
            self.bus.emit(
                now,
                EventKind::Other("tool.receipt_unsettled".to_owned()),
                None,
                None,
                json!({
                    "stream": format!("{stream:?}"),
                    "status": format!("{status:?}"),
                    "disposition": disposition,
                    "uncertain": uncertain,
                }),
            );
        }
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    pub fn kernel(&self) -> &Kernel {
        self.harness.kernel()
    }

    pub fn kernel_mut(&mut self) -> &mut Kernel {
        self.harness.kernel_mut()
    }

    pub fn harness(&self) -> &Harness {
        &self.harness
    }

    pub fn harness_mut(&mut self) -> &mut Harness {
        &mut self.harness
    }

    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    pub fn scene(&self) -> &SceneState {
        &self.scene
    }

    pub fn rounds(&self) -> &RoundTable {
        &self.rounds
    }

    pub fn rounds_mut(&mut self) -> &mut RoundTable {
        &mut self.rounds
    }

    pub fn bridge(&self) -> &DeviceBridge {
        &self.bridge
    }

    pub fn bridge_mut(&mut self) -> &mut DeviceBridge {
        &mut self.bridge
    }

    pub fn preroll(&self) -> &PreRoll {
        &self.preroll
    }

    pub fn preroll_mut(&mut self) -> &mut PreRoll {
        &mut self.preroll
    }

    /// Operator/test tuning for the bounded fresh-reply readiness wait: lower
    /// or restore it in microseconds, never above the hard 250 ms constant. A
    /// zero budget disables waiting; expired waits fail closed with diagnostics
    /// and keep the encode asynchronous. This does not change tiny/frame rules.
    pub fn set_preroll_reply_readiness_budget_us(&mut self, budget_us: u64) {
        self.preroll_reply_readiness_budget = Duration::from_micros(budget_us)
            .min(crate::host::preroll::REPLY_READINESS_WALL_BUDGET);
    }

    /// The latest frame the host published to program threads.
    pub fn frames(&self) -> &Arc<FrameStore> {
        &self.frames
    }

    pub fn programs(&self) -> &ProgramRegistry {
        &self.programs
    }
    /// The macro registry, grant store and invocation records.
    pub fn macro_runner(&self) -> &crate::macros::MacroRunner {
        &self.macro_runner
    }
    /// Host-only macro management: authorize approvers, inspect or retire.
    pub fn macro_runner_mut(&mut self) -> &mut crate::macros::MacroRunner {
        &mut self.macro_runner
    }
    /// Model requests issued by explicit macro model steps, billed apart from
    /// the caller round's own request.
    pub fn macro_model_requests(&self) -> u64 {
        self.macro_model_requests
    }
    /// Accepted model-stream payload bytes reserved right now by this Host
    /// across both pools (bounded by
    /// `payload_budget::HOST_ACCEPTED_PAYLOAD_MAX_BYTES`).
    pub fn accepted_payload_reserved(&self) -> u64 {
        self.payload_budget.reserved_total()
    }
    /// Accepted payload bytes reserved right now by ordinary LLM streams
    /// (bounded by `llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES`).
    pub fn normal_model_payload_reserved(&self) -> u64 {
        self.payload_budget.reserved_normal()
    }
    /// Accepted payload bytes reserved right now by pending macro model
    /// steps (bounded by `macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES`).
    pub fn macro_model_payload_reserved(&self) -> u64 {
        self.payload_budget.reserved_macro()
    }
    /// Read-only accepted-payload snapshot:
    /// `{"total":{"reserved","limit"},"normal":{...},"macro":{...}}`.
    pub fn payload_budget_snapshot(&self) -> Value {
        self.payload_budget.snapshot_json()
    }
    /// Test-only: replace this Host's accepted-payload ledger before any
    /// model stream has reserved bytes. `HostAcceptedPayloadBudget::with_limits`
    /// clamps every limit to the built-in ceiling, so this can only tighten
    /// the budget; production hosts always keep the built-in ledger and no
    /// HostConfig field or environment switch reaches it.
    ///
    /// The replacement fails closed (panics) while any ordinary model round is
    /// live or any other owner still holds the current ledger `Arc`: an open
    /// normal stream captures the ledger when its `ChannelSource` is built, so
    /// swapping it then would let old and new streams charge two ledgers and
    /// exceed the replacement total. Both ledgers must also be idle. This seam
    /// stays compiled because integration tests are separate crates and cannot
    /// see `#[cfg(test)]` items, and a Cargo test feature would gate whole test
    /// targets/invocations; the checks above are the fail-closed boundary.
    #[doc(hidden)]
    pub fn set_accepted_payload_budget_for_test(&mut self, budget: payload_budget::HostAcceptedPayloadBudget) {
        assert!(self.llm_rounds.is_empty(), "cannot replace the Host accepted-payload budget while model rounds are live: their streams captured the current ledger");
        assert_eq!(Arc::strong_count(&self.payload_budget), 1, "cannot replace the Host accepted-payload budget while another owner still holds the current ledger");
        assert!(self.payload_budget.is_idle(), "the Host accepted-payload budget still has live reservations");
        assert!(budget.is_idle(), "the replacement accepted-payload budget must start empty");
        self.payload_budget = Arc::new(budget);
    }
    /// Characters currently bound to macro versions for one Trigger.
    pub fn macro_bindings(&self, handle: Handle) -> &[macro_host::MacroBinding] {
        self.macro_bindings.get(&handle).map_or(&[], Vec::as_slice)
    }
    /// The last recorded macro result for rounds the Trigger started itself
    /// (a direct macro target) or invoked through a model round. Refused
    /// starts are recorded too. `None` before the Trigger's first attempt.
    pub fn last_macro_result(&self, handle: Handle) -> Option<&Value> {
        self.macro_results.get(&handle)
    }
    /// Install or clear the host ACL data scope of a calling Trigger. Macro
    /// steps intersect this with the macro's own `data_scope` before running.
    pub fn set_caller_scope(
        &mut self,
        handle: Handle,
        scope: Option<crate::macros::DataScope>,
    ) -> bool {
        if self.kernel().target(handle).is_none() {
            return false;
        }
        match scope {
            Some(scope) => {
                self.caller_scopes.insert(handle, scope);
            }
            None => {
                self.caller_scopes.remove(&handle);
            }
        }
        true
    }
    /// The host ACL data scope installed for a calling Trigger, if any.
    pub fn caller_scope(&self, handle: Handle) -> Option<&crate::macros::DataScope> {
        self.caller_scopes.get(&handle)
    }

    /// Monotonic microseconds of the last step.
    pub fn now(&self) -> u64 {
        self.now
    }

    /// Every live contract-configured instance, by slot order.
    pub fn live_handles(&self) -> Vec<Handle> {
        let kernel = self.harness.kernel();
        kernel
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.state != crate::State::Vacant && slot.config.is_some())
            .map(|(index, slot)| Handle {
                kernel: kernel.id,
                slot: index,
                generation: slot.generation,
            })
            .collect()
    }

    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// Cross-thread handle for the trusted local voice gate/embedder. It does
    /// not borrow the Host; Stop latches atomically and wakes this host.
    pub fn voice_control_handle(&self) -> VoiceControlHandle {
        VoiceControlHandle { shared: self.voice_shared.clone() }
    }

    pub fn is_estopped(&self) -> bool {
        self.estopped.is_some()
    }

    pub fn estop_reason(&self) -> Option<&str> {
        self.estopped.as_deref()
    }

    /// The host-local provenance of an image URL that a previous round
    /// actually used (suffix or committed history). Committed history carries
    /// only the URL, so this index restores the original captured timestamp
    /// and hard evidence deadline for the later round that reads it again.
    pub(super) fn image_evidence(&self, url: &str) -> Option<ImageEvidenceStamp> {
        self.image_evidence.get(&image_evidence_key(url)).copied()
    }

    /// Remember the oldest observed provenance for an image URL used by this
    /// assembly. Reusing the same URL with a later capture never makes an
    /// older history frame look fresh; equal captures keep the stricter deadline.
    pub(super) fn remember_image_evidence(&mut self, used: impl IntoIterator<Item = UsedImageEvidence>) {
        for stamp in used {
            match self.image_evidence.entry(stamp.key) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(ImageEvidenceStamp { captured_us: stamp.captured_us, deadline_us: stamp.deadline_us });
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    let current = slot.get_mut();
                    if stamp.captured_us < current.captured_us {
                        *current = ImageEvidenceStamp { captured_us: stamp.captured_us, deadline_us: stamp.deadline_us };
                    } else if stamp.captured_us == current.captured_us {
                        current.deadline_us = match (current.deadline_us, stamp.deadline_us) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                    }
                }
            }
        }
    }

    /// Whether a model transport is configured. Every admission closure the
    /// host hands to the kernel answers with this: without a model, no model
    /// round starts and none is charged.
    pub fn model_configured(&self) -> bool {
        self.model.is_some()
    }

    /// Model rounds the scheduler started and model requests the host sent.
    /// A host without a model transport keeps both at zero.
    pub fn model_counters(&self) -> (u64, u64) {
        (self.model_rounds, self.model_requests)
    }

    /// Deprecated compatibility pool. It is kept only so existing callers can
    /// still compile; neither a model round nor `register` reads it. Use
    /// `staged_for_mut(handle)` or `stage_for_live(block)` for trusted staged
    /// inputs; everything here is inert.
    pub fn prepared_mut(&mut self) -> &mut assembly::PreparedInputs {
        &mut self.prepared
    }

    /// The trusted embedding staging area for one live Trigger incarnation.
    /// A block installed here is visible only to rounds whose source is this
    /// exact Handle (kernel + slot + generation) and whose configuration
    /// version is the current version of that instance. A new incarnation, a
    /// slot reuse, a configuration edit or a retired Trigger therefore never
    /// reads blocks staged for an earlier scope. Returns None for a stale handle.
    pub fn staged_for_mut(&mut self, handle: Handle) -> Option<&mut assembly::PreparedInputs> {
        if !self.live_handles().contains(&handle) {
            return None;
        }
        let version = self.harness.kernel().state(handle)?.version().get();
        Some(self.staged.entry((handle, version)).or_default())
    }

    /// Stage copies of one block for every currently live configured instance,
    /// each under its own Handle and current configuration version. This is
    /// the explicit trusted embedding/test helper for a multi-instance host;
    /// it grants no cross-instance lookup and does not widen any rights or ROI.
    /// Stage one real decoded audio capture for every currently live configured
    /// instance, using the host's current scene generation. This is the only
    /// convenience entry added for file-backed PCM; it delegates to the same
    /// scoped `stage_for_live` path as other staged inputs and grants no new
    /// rights. `feed` is the audio block index/recipe feed id, `captured_us` is
    /// the host monotonic instant the embedder read the capture. The file
    /// producer is not a microphone/ASR/full-duplex producer.
    pub fn stage_captured_audio(&mut self, audio: &crate::media::audio::CapturedAudio, feed: u32, captured_us: u64) -> usize {
        let generation = self.scene().generation;
        self.stage_for_live(audio.prepared_block(feed, generation, captured_us))
    }

    pub fn stage_for_live(&mut self, block: assembly::PreparedBlock) -> usize {
        let handles = self.live_handles();
        let mut staged = 0usize;
        for handle in handles {
            if let Some(inputs) = self.staged_for_mut(handle) {
                inputs.install(block.clone());
                staged += 1;
            }
        }
        staged
    }

    /// What staged blocks a round of `source` at `version` may see: only the
    /// scoped map of that exact Handle and current configuration version.
    /// There is no fallback to the unscoped pending pool: blocks staged after
    /// registration, blocks of another incarnation/version and blocks from a
    /// moved scene generation never reach this round through it.
    pub(crate) fn staged_for_round(&self, source: Handle, version: u64) -> &assembly::PreparedInputs {
        if let Some(inputs) = self.staged.get(&(source, version)) {
            return inputs;
        }
        static EMPTY: std::sync::OnceLock<assembly::PreparedInputs> = std::sync::OnceLock::new();
        EMPTY.get_or_init(assembly::PreparedInputs::new)
    }

    /// Staged latency buckets of the model rounds.
    pub fn latency(&self) -> &crate::timing::TimelineStore {
        &self.latency
    }

    /// Model rounds the host is driving.
    pub fn llm_rounds(&self) -> &[ModelRound] {
        &self.llm_rounds
    }

    /// Counters of the resident pool the in-process program runner uses.
    pub fn program_pool_metrics(&self) -> Option<crate::pool::Metrics> {
        self.runners.iter().find_map(|runner| runner.pool_metrics())
    }

    /// Encodes for a request URL this host made on its own thread. A round
    /// that takes a ready block makes none.
    pub fn image_url_calls(&self) -> usize {
        self.image_url_calls.load(Ordering::Relaxed)
    }

    /// Whether any program runner still has an invocation in flight.
    pub fn programs_busy(&self) -> bool {
        self.runners.iter().any(|runner| runner.busy())
    }

    /// Bind a configuration to a vacant slot. The kernel validates it; the
    /// host reports the creation on the bus.
    pub fn register(
        &mut self,
        slot: usize,
        ring: Ring,
        rights: crate::Rights,
        config: Arc<TriggerConfig>,
        now: u64,
    ) -> Result<Handle, RegisterError> {
        // A Symbols Trigger must bind something it may execute before it is
        // registered: no request is sent for an inert table.
        let symbol_offers = self
            .kernel()
            .config_symbol_offers(&config)
            .map_err(RegisterError::Binding)?;
        // A static symbol whose action has no host effect mapping would be
        // advertised and then refused only after a model round was paid for.
        for (name, offer) in &symbol_offers {
            if let crate::prompt::Offer::Symbol { action, .. } = offer
                && intents::effect_of_action(action).is_none()
            {
                return Err(RegisterError::Binding(
                    crate::prompt::BindError::UnsupportedAction(name.clone()),
                ));
            }
        }
        if !symbol_offers.is_empty()
            && !symbol_offers
                .iter()
                .any(|(_, offer)| rights.contains(crate::prompt::offer_rights(offer)))
        {
            return Err(RegisterError::Binding(crate::prompt::BindError::NoUsableSymbol));
        }
        // Voice and temporary-raise budgets are binding effects of the host.
        // Refuse a value the configured admission cannot honour before any
        // slot is taken, instead of accepting a field that can never apply.
        if let Some(reason) = self.harness.kernel().budget_refusal(&config, None, now) {
            return Err(RegisterError::Budget(reason));
        }
        let handle = self
            .harness
            .kernel_mut()
            .register_config(slot, ring, rights, config.clone(), now)?;
        self.apply_budget(handle, &config, now, now);
        // A model instance needs an immutable prefix before its first round.
        if assembly::is_model(&config) {
            // Only tools this Trigger may actually use under its Ring and
            // protocol enter its prefix; the live core_allowed filter then
            // removes `macro` until the Trigger holds a usable use grant.
            let protocol = assembly::protocol_of(&config);
            let names = assembly::core_tool_names_for(self, ring, protocol);
            let allowed = assembly::allowed_core_names(self, handle, ring, protocol);
            if let Some(point) = assembly::prefix_for_names(&config, &names) {
                // The archive stamps this exact Arc's `storage` with (key, node id).
                // Binding a different equal-valued Arc would make the first commit
                // re-save the whole initial prefix as a second root.
                #[cfg(feature = "sqlite")]
                if self.archive.is_wired() {
                    self.archive
                        .save(Some(handle), &point)
                        .map_err(|error| RegisterError::Archive(error.to_string()))?;
                    self.archive_owned.insert(handle);
                }
                self.harness
                    .kernel_mut()
                    .bind_config_prompt_with_core(handle, point, Arc::new(allowed));
                #[cfg(feature = "sqlite")]
                self.ensure_archive_grants();
            }
        }
        // Bind the effective declarative guards before returning the handle.
        // Missing/unusable program entries are installed as fail-closed checks
        // so every later action has a concrete refusal reason and zero device
        // action, and a tg edit/copy/reincarnation goes through the same sync.
        self.sync_guards(now);
        // A newly live frame_change Trigger must be represented immediately so
        // next_wake_us (before any next step) offers local sampling and a
        // programmatic register cannot sleep until an unrelated wake.
        self.sync_change_watch(now);
        Ok(handle)
    }

    /// Register one Trigger resolved from the host configuration, applying the
    /// host-only policy fields that are not part of its contract configuration.
    /// `hr-host` uses this for every configured Trigger. `register` keeps its
    /// old meaning for in-process callers and never opens the complete grammar
    /// by itself.
    pub fn register_planned(
        &mut self,
        trigger: &config::PlannedTrigger,
        now: u64,
    ) -> Result<Handle, RegisterError> {
        let handle = self.register(trigger.slot, trigger.ring, trigger.rights, trigger.config.clone(), now)?;
        // Host-only archive credentials from the formal plan. They never enter
        // TriggerConfig and therefore never appear in model tg get or edits.
        self.set_clearance(handle, trigger.clearance);
        self.set_content_classes(handle, trigger.content_classes);
        if trigger.management {
            let enabled = self.harness.kernel_mut().enable_management(handle, true);
            if !enabled {
                // Resolution refuses every shape that cannot act on the switch.
                // A hand-built plan that skipped it must not look successful.
                self.harness.kernel_mut().revoke(None, handle, crate::Rights::ALL, |_, _, _| true);
                return Err(RegisterError::Prompt);
            }
        }
        if matches!(trigger.execution, config::ExecutionMode::MacroOnly | config::ExecutionMode::MacroSelector) {
            if !self.harness.kernel_mut().set_macro_only(handle, true) {
                self.harness.kernel_mut().revoke(None, handle, crate::Rights::ALL, |_, _, _| true);
                return Err(RegisterError::Prompt);
            }
            if trigger.execution == config::ExecutionMode::MacroSelector {
                if !self.harness.kernel().macro_selector(handle)
                    || !macro_host::refresh_selector(self, handle)
                {
                    self.harness.kernel_mut().revoke(None, handle, crate::Rights::ALL, |_, _, _| true);
                    return Err(RegisterError::Prompt);
                }
            }
        }
        Ok(handle)
    }

    fn budget_fields(config: &TriggerConfig) -> BudgetFields {
        let budget = &config.limits.budget;
        BudgetFields {
            rpm_class: budget.rpm_class,
            burst: budget.burst,
            burst_ttl_ms: budget.burst_ttl_ms,
        }
    }

    /// Seed the reconciled-budget table from every restored live configuration.
    /// Admission is not checkpointed, so these declarations have no grant yet
    /// (`anchor: None`): an unrelated first edit keeps it that way, while an
    /// explicit burst/TTL edit after recovery can be compared with the restored
    /// declaration and applies immediately from its effective instant.
    fn seed_restored_budgets(&mut self) {
        for handle in self.live_handles() {
            let Some(config) = self.harness.kernel().config(handle).cloned() else {
                continue;
            };
            let fields = Self::budget_fields(&config);
            self.budget_applied.insert(handle, AppliedBudget { fields, anchor: None });
        }
    }

    /// The fixed deadline of a raise granted at `anchor`: every later TTL edit
    /// is measured from that original anchor, never from the edit instant.
    fn budget_deadline(anchor: u64, ttl_ms: Option<u64>) -> u64 {
        match ttl_ms {
            Some(ms) => anchor.saturating_add(ms.saturating_mul(1000)),
            None => u64::MAX,
        }
    }

    fn refuse_budget(&mut self, handle: Handle, now: u64) {
        self.bus.emit(
            now,
            EventKind::Other("budget.refused".to_owned()),
            Some(handle),
            None,
            json!({"reason": "the admission refused a budget binding that had passed its check"}),
        );
    }

    /// Refresh the voice lane for an effective configuration. This is
    /// idempotent and runs for every effective edit, independently of the
    /// temporary raise: the admission is not checkpointed, so a recovered
    /// voice owner must bind again even when the edit did not touch budget.
    fn refresh_voice_budget(&mut self, handle: Handle, config: &TriggerConfig) -> bool {
        let kernel = self.harness.kernel_mut();
        let voice = config.limits.budget.rpm_class == RpmClass::Voice;
        if voice {
            let owned_elsewhere = kernel.voice_binding().is_some_and(|owner| owner != handle);
            owned_elsewhere || kernel.bind_voice(handle).is_none()
        } else {
            kernel.unbind_voice(handle);
            false
        }
    }

    /// The admission has one live owner for the temporary raise. The formal
    /// checks already refuse another owner; never overwrite a live one here.
    fn burst_owned_elsewhere(&self, handle: Handle, now: u64) -> bool {
        self.harness
            .kernel()
            .active_burst()
            .is_some_and(|(owner, _, expires)| owner != handle && now < expires)
    }

    fn grant_burst_checked(&mut self, handle: Handle, extra: u32, until: u64, now: u64) -> bool {
        if self.burst_owned_elsewhere(handle, now) {
            return false;
        }
        self.harness
            .kernel_mut()
            .grant_burst(handle, extra as usize, until)
            .is_some()
    }

    /// Establish a new raise anchored at the effective instant `at`.
    /// `now` is the host clock when the edit is processed. If the new lifetime
    /// has already elapsed by `now`, no live grant is left behind: any old
    /// record of this owner is withdrawn and only the original anchor is kept
    /// (`Some(at)`) for a later explicit TTL extension. Returns `(anchor,
    /// refused)`.
    fn start_burst(
        &mut self,
        handle: Handle,
        extra: u32,
        fields: BudgetFields,
        at: u64,
        now: u64,
    ) -> (Option<u64>, bool) {
        let until = Self::budget_deadline(at, fields.burst_ttl_ms);
        if until > now {
            if self.grant_burst_checked(handle, extra, until, now) {
                (Some(at), false)
            } else {
                (None, true)
            }
        } else if self.burst_owned_elsewhere(handle, now) {
            (Some(at), true)
        } else {
            self.harness.kernel_mut().withdraw_burst(handle);
            (Some(at), false)
        }
    }

    /// Bind the budget of a newly registered or newly created handle. A raise
    /// is anchored at its creation/effective instant `at`; `now` is the host
    /// clock when this binding is processed. A lifetime already elapsed by
    /// `now` is recorded only as an expired anchor (and never left live in the
    /// admission). No lifetime means until the host removes/replaces it.
    fn apply_budget(&mut self, handle: Handle, config: &TriggerConfig, at: u64, now: u64) -> bool {
        let fields = Self::budget_fields(config);
        let mut refused = self.refresh_voice_budget(handle, config);
        let mut anchor = None;
        if let Some(extra) = fields.burst {
            let (grant_anchor, refused_grant) = self.start_burst(handle, extra, fields, at, now);
            anchor = grant_anchor;
            refused = refused || refused_grant;
        } else {
            self.harness.kernel_mut().withdraw_burst(handle);
        }
        self.budget_applied.insert(handle, AppliedBudget { fields, anchor });
        if refused {
            self.refuse_budget(handle, now);
        }
        refused
    }

    /// Reconcile the budget of an effective replacement against the declaration
    /// last applied on this admission. Voice is refreshed every time. The raise
    /// is touched only when its binding leaves really differ:
    /// - a `burst_ttl_ms` edit moves the deadline to `original anchor + TTL`
    ///   (shortening can never move it later; a deadline already past withdraws
    ///   the old grant immediately so it cannot outlive the edit);
    /// - a burst-amount-only edit preserves `until` (also when already expired)
    ///   and updates only the cap;
    /// - removing burst withdraws it; adding burst again (or the first grant on
    ///   an admission with no applied grant) anchors a new lifetime at `at`;
    /// - an unrelated effective edit, or the first edit after checkpoint
    ///   restoration (which has no admission grant), changes nothing and only
    ///   records the effective baseline.
    /// The anchor of a new grant (or a TTL edit) is the effective instant `at`,
    /// while `now` is the host clock when the event is processed: a lifetime
    /// that has already elapsed by `now` withdraws/withholds the raise.
    fn sync_effective_budget(&mut self, handle: Handle, config: &TriggerConfig, at: u64, now: u64) -> bool {
        let desired = Self::budget_fields(config);
        let mut refused = self.refresh_voice_budget(handle, config);
        let Some(prev) = self.budget_applied.get(&handle).copied() else {
            // Defensive fallback: a live handle without a reconciled declaration
            // (recovery normally seeds it from the restored effective config) only
            // records this baseline. It must not create or re-arm a raise; voice
            // was refreshed above independently.
            self.budget_applied.insert(handle, AppliedBudget { fields: desired, anchor: None });
            if refused {
                self.refuse_budget(handle, now);
            }
            return refused;
        };
        if prev.fields == desired {
            if refused {
                self.refuse_budget(handle, now);
            }
            return refused;
        }
        let ttl_changed = prev.fields.burst_ttl_ms != desired.burst_ttl_ms;
        let amount_changed = prev.fields.burst != desired.burst;
        let mut anchor = prev.anchor;
        match (prev.fields.burst, desired.burst) {
            (None, None) => {
                anchor = None;
            }
            (Some(_), None) => {
                // Withdrawal only clears a raise this handle owns, so another
                // Trigger's live raise is never a reason to refuse the
                // removal of this handle's own declaration.
                self.harness.kernel_mut().withdraw_burst(handle);
                anchor = None;
            }
            (None, Some(extra)) => {
                let (grant_anchor, refused_grant) = self.start_burst(handle, extra, desired, at, now);
                anchor = grant_anchor;
                refused = refused || refused_grant;
            }
            (Some(_), Some(extra)) => {
                if let Some(grant_anchor) = prev.anchor {
                    if ttl_changed {
                        let until = Self::budget_deadline(grant_anchor, desired.burst_ttl_ms);
                        if until > now {
                            if self.grant_burst_checked(handle, extra, until, now) {
                                anchor = Some(grant_anchor);
                            } else {
                                refused = true;
                            }
                        } else if self.burst_owned_elsewhere(handle, now) {
                            refused = true;
                        } else {
                            // The new deadline is already past. Do not hand a
                            // non-future deadline to grant_burst (which would
                            // refuse it and leave the old, longer grant intact).
                            // Withdraw this owner's grant now; keep the original
                            // anchor so a later explicit TTL extension still
                            // measures from that anchor.
                            self.harness.kernel_mut().withdraw_burst(handle);
                            anchor = Some(grant_anchor);
                        }
                    } else if amount_changed {
                        // Preserve the deadline (and an expired grant's expiry):
                        // only the extra cap changes, even while expired. A
                        // withdrawn grant is not recreated by an amount edit.
                        let current_until = Self::budget_deadline(grant_anchor, prev.fields.burst_ttl_ms);
                        if current_until <= now {
                            if self.burst_owned_elsewhere(handle, now) {
                                refused = true;
                            } else {
                                self.harness.kernel_mut().withdraw_burst(handle);
                            }
                        } else {
                            let updated = self.harness.kernel_mut().resize_burst(handle, extra as usize);
                            if !updated && self.burst_owned_elsewhere(handle, now) {
                                refused = true;
                            }
                        }
                        anchor = Some(grant_anchor);
                    }
                    // Only rpm_class changed: voice was refreshed above; the
                    // raise's amount and deadline stay exactly as granted.
                } else if ttl_changed || amount_changed {
                    // A recovered baseline had no grant on this fresh admission.
                    // An explicit burst or TTL edit establishes one from its
                    // effective edit instant; unrelated edits never reach here.
                    let (grant_anchor, refused_grant) = self.start_burst(handle, extra, desired, at, now);
                    anchor = grant_anchor;
                    refused = refused || refused_grant;
                }
            }
        }
        self.budget_applied.insert(handle, AppliedBudget { fields: desired, anchor });
        if refused {
            self.refuse_budget(handle, now);
        }
        refused
    }

    /// The prefix the next round runs from after a model round committed
    /// `branch` from `base` under `context.rewind_after = turns`. Every
    /// `turns` commits the following branch returns to the prefix the cycle
    /// started from (`anchor`); until then it advances to `branch` as without
    /// the field. A round whose base is not the recorded cursor (the anchor was
    /// edited, retargeted or rewound elsewhere) restarts the count from the
    /// prefix that round actually ran from, so stale depth never rewinds to an
    /// unrelated prefix. `turns` is validated to be 1..=100; zero is a no-op.
    fn rewind_next(
        &mut self,
        source: Handle,
        base: Arc<crate::prompt::CachePoint>,
        branch: Arc<crate::prompt::CachePoint>,
        turns: u64,
    ) -> Arc<crate::prompt::CachePoint> {
        if turns == 0 {
            self.rewind.remove(&source);
            return branch;
        }
        let entry = self.rewind.entry(source).or_insert_with(|| RewindCursor {
            anchor: base.clone(),
            cursor: base.clone(),
            depth: 0,
        });
        if !Arc::ptr_eq(&entry.cursor, &base) {
            entry.anchor = base.clone();
            entry.cursor = base;
            entry.depth = 0;
        }
        entry.depth = entry.depth.saturating_add(1);
        if entry.depth >= turns {
            entry.depth = 0;
            entry.cursor = entry.anchor.clone();
            entry.anchor.clone()
        } else {
            entry.cursor = branch.clone();
            branch
        }
    }

    /// The instance label (`T1`, `T2.3`, ...) of a live or retired Handle.
    pub fn trigger_label(&self, handle: Handle) -> String {
        crate::harness::id(handle)
    }

    /// The archive every model round shares with the Harness.
    #[cfg(feature = "sqlite")]
    pub fn archive(&self) -> &crate::archive_host::ArchiveHost {
        &self.archive
    }

    /// Mutable access for host-side grants, labels and inspection.
    #[cfg(feature = "sqlite")]
    pub fn archive_mut(&mut self) -> &mut crate::archive_host::ArchiveHost {
        &mut self.archive
    }

    /// The last budget-triggered compaction plan reported for `trigger`
    /// (W6.7): what was over budget, the ordered Keep/Delete/Edit steps, the
    /// privileges each step needs and whether the plan fits. `None` until an
    /// assembly found a fitting plan over committed history.
    #[cfg(feature = "sqlite")]
    pub fn compaction_plan(&self, trigger: Handle) -> Option<&crate::budget::CompactionPlan> {
        self.compaction_plans.get(&trigger)
    }

    /// Authorize `trigger` to execute its own reported compaction plan: the
    /// next assembly that still needs history compaction applies every step
    /// through `ArchiveHost::edit` (so the archive Edit ACL is checked as
    /// well), publishes new immutable edit node(s), retargets the round to the
    /// new prefix and assembles it again. No extra model call is made.
    #[cfg(feature = "sqlite")]
    pub fn authorize_compaction(&mut self, trigger: Handle) {
        self.compaction_authorized.insert(trigger);
    }

    /// Withdraw a previous `authorize_compaction`: later budget-triggered
    /// compactions for this Trigger are reported and not executed again.
    #[cfg(feature = "sqlite")]
    pub fn withdraw_compaction_authorization(&mut self, trigger: Handle) {
        self.compaction_authorized.remove(&trigger);
    }

    /// Whether the host authorized history compaction for `trigger`.
    #[cfg(feature = "sqlite")]
    pub fn compaction_authorized(&self, trigger: Handle) -> bool {
        self.compaction_authorized.contains(&trigger)
    }

    /// Record and report a fitting compaction plan for `trigger`. The bus
    /// event `compaction.planned` carries the plan so an owner can allow or
    /// refuse it before any committed item is changed.
    #[cfg(feature = "sqlite")]
    pub(crate) fn record_compaction_plan(
        &mut self,
        trigger: Handle,
        plan: &crate::budget::CompactionPlan,
        now: u64,
    ) {
        self.bus.emit(
            now,
            EventKind::Other("compaction.planned".to_owned()),
            Some(trigger),
            None,
            json!({
                "trigger": crate::harness::id(trigger),
                "before_tokens": plan.before_tokens,
                "after_tokens": plan.after_tokens,
                "limit": plan.limit,
                "steps": plan.steps.len(),
                "step_kinds": plan.steps.iter().map(|step| format!("{:?}", step.kind)).collect::<Vec<_>>(),
                "authorization_required": plan.steps.iter().filter(|step| step.authorization.required).count(),
                "plan": plan,
            }),
        );
        self.compaction_plans.insert(trigger, plan.clone());
    }

    /// Set a Trigger's clearance in both the archive and the Harness node
    /// anchor resolver. This is the single setter the host should use.
    pub fn set_clearance(&mut self, handle: Handle, clearance: u8) {
        self.harness.set_clearance(handle, clearance);
        #[cfg(feature = "sqlite")]
        self.archive.set_clearance(handle, clearance);
    }

    /// Set the Trigger's allowed semantic content categories in both the
    /// ArchiveHost (SQL/edit/round intent principal) and Harness (node
    /// anchors/new/copy/macro paths). Host-only; at most the categories
    /// configured for this Trigger are intended, and lowering takes effect on
    /// the next read/round without touching already-sent requests.
    pub fn set_content_classes(
        &mut self,
        handle: Handle,
        classes: crate::content_class::ContentClass,
    ) {
        self.harness.set_content_classes(handle, classes);
        #[cfg(feature = "sqlite")]
        self.archive.set_content_classes(handle, classes);
    }

    #[cfg(not(feature = "sqlite"))]
    pub fn apply_recovered_static_policy(
        &mut self, _: Handle, _: crate::Ring, _: u8, _: crate::content_class::ContentClass,
    ) -> Result<(u8, crate::content_class::ContentClass), String> {
        Err("recovery requires SQLite archive support".to_owned())
    }

    /// hr-host recovered static adoption: the recovered snapshot and current
    /// trusted plan are both authoritative. Apply the safe intersection (min
    /// clearance, class bits intersection) to BOTH sides, then verify the
    /// Archive principal and Harness credential maps agree. This preserves a
    /// dynamic host-set downgrade stored in the snapshot and never resurrects a
    /// privilege removed by current config or an old pre-P05 snapshot (zero).
    #[cfg(feature = "sqlite")]
    pub fn apply_recovered_static_policy(
        &mut self,
        handle: Handle,
        ring: crate::Ring,
        configured_clearance: u8,
        configured_classes: crate::content_class::ContentClass,
    ) -> Result<(u8, crate::content_class::ContentClass), String> {
        let restored = self.archive.principal_for(handle, ring).ok_or_else(|| "recovered static Trigger has no Archive principal".to_owned())?;
        let clearance = restored.clearance().min(configured_clearance);
        let classes = crate::content_class::ContentClass(restored.allowed_classes().bits() & configured_classes.bits());
        self.set_clearance(handle, clearance);
        self.set_content_classes(handle, classes);
        let after = self.archive.principal_for(handle, ring).ok_or_else(|| "recovered static Trigger lost its Archive principal".to_owned())?;
        if after.clearance() != clearance || after.allowed_classes() != classes {
            return Err(format!("recovered static Trigger P05 principal disagrees after adoption (override or stale identity): clearance {} expected {}, classes {:?} expected {:?}", after.clearance(), clearance, after.allowed_classes().bits(), classes.bits()));
        }
        let harness = self.harness.checkpoint_export().map_err(|error| error.to_string())?;
        let id = crate::harness::id(handle);
        let harness_clearance = harness.clearance.get(&id).copied().unwrap_or(0);
        let harness_classes = harness.classes.as_ref().and_then(|map| map.get(&id)).copied().unwrap_or_default();
        if harness_clearance != clearance || harness_classes != classes {
            return Err(format!("recovered static Trigger P05 Harness/Archive disagree after adoption: Harness clearance {harness_clearance} classes {:?}, Archive clearance {clearance} classes {:?}", harness_classes.bits(), classes.bits()));
        }
        Ok((clearance, classes))
    }
    /// Host-only audited content label operation on an archived node.
    #[cfg(feature = "sqlite")]
    pub fn label_content(
        &mut self,
        node: i64,
        add: crate::content_class::ContentClass,
        remove: crate::content_class::ContentClass,
    ) -> Result<crate::history::ContentLabelAudit, crate::archive_host::Error> {
        let who = crate::history::Principal::host();
        self.archive.label_content(&who, node, add, remove)?;
        let audits = self.archive.content_label_audit()?;
        let audit = audits.into_iter().rev().find(|a| a.node == node).ok_or_else(|| {
            crate::archive_host::Error::Rejected("content label audit row is missing".into())
        })?;
        self.bus.emit(
            self.now,
            EventKind::Other("content.labels.changed".to_owned()),
            None,
            None,
            json!({
                "node": node,
                "before": audit.before.names(),
                "added": audit.added.names(),
                "removed": audit.removed.names(),
                "after": audit.after.names(),
                "actor": audit.actor,
            }),
        );
        Ok(audit)
    }

    /// Host-only explicit item label on a leaf archived node view, with an
    /// audited union raise of the node's content_classes. No model tg command
    /// and no classifier can call this.
    #[cfg(feature = "sqlite")]
    pub fn label_item(
        &mut self,
        node: i64,
        pos: usize,
        add: crate::content_class::ContentClass,
        remove: crate::content_class::ContentClass,
    ) -> Result<crate::history::ItemLabelAudit, crate::archive_host::Error> {
        let who = crate::history::Principal::host();
        let audit = self.archive.label_item(&who, node, pos, add, remove)?;
        self.bus.emit(
            self.now,
            EventKind::Other("content.item.labels.changed".to_owned()),
            None,
            None,
            json!({
                "node": node,
                "pos": pos,
                "before": audit.before.names(),
                "added": audit.added.names(),
                "removed": audit.removed.names(),
                "after": audit.after.names(),
                "actor": audit.actor,
            }),
        );
        Ok(audit)
    }

    /// Host-only item-aware projection helper. The host explicitly supplies
    /// the allowed class mask and marker; no automatic classification occurs.
    #[cfg(feature = "sqlite")]
    pub fn project_visible(
        &mut self,
        source: i64,
        allowed: crate::content_class::ContentClass,
        redaction_marker: &str,
    ) -> Result<i64, crate::archive_host::Error> {
        self.archive.project_visible(source, allowed, redaction_marker)
    }

    /// Issue one configured root grant through the production path used by
    /// `hr-host` (`triggers[].root_grants`): the Harness records the contract
    /// permission, and a `read`/`get` grant also gives the holder archive
    /// Read on the target Trigger's current branch. The grant is issued as the
    /// trusted host and remembered (with its authorization source) so
    /// `withdraw_root` or a real `tg revoke` can release exactly the archive
    /// rows that source created without clearing another live source.
    pub fn allow_root(&mut self, holder: Handle, target: Handle, op: &str) -> Result<(), String> {
        #[cfg(feature = "sqlite")]
        let existed = self.harness.has(holder, target, op);
        self.harness
            .allow(holder, target, op)
            .map_err(|error| format!("the harness refused `{op}`: {error:?}"))?;
        #[cfg(feature = "sqlite")]
        if self.archive.is_wired() && root_read_op(op) {
            self.reconcile_archive_reads(None);
            if let Err(error) = self.mirror_archive_read(holder, target, op) {
                if !existed {
                    self.harness.withdraw(holder, target, op);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// A self-withdrawal also removes the bootstrap Read, never its Edit.
    pub fn withdraw_root(&mut self, holder: Handle, target: Handle, op: &str) {
        self.harness.withdraw(holder, target, op);
        #[cfg(feature = "sqlite")]
        self.reconcile_archive_reads((holder == target && root_read_op(op)).then_some(holder));
    }

    #[cfg(feature = "sqlite")]
    fn mirror_archive_read(
        &mut self,
        holder: Handle,
        target: Handle,
        op: &str,
    ) -> Result<(), String> {
        // A grant can already be gone when its notification is consumed.
        let Some(source) = self.harness.archive_read_source(holder, target, op) else {
            return Ok(());
        };
        let Some(node) = self.target_archive_node(target) else {
            if self
                .harness
                .kernel()
                .config(target)
                .is_some_and(|config| config.target.kind == TargetKind::Llm)
            {
                return Err(format!(
                    "root grant `{op}` names a model target with no archived branch: {target:?}"
                ));
            }
            return Ok(());
        };
        let grant_id = self
            .archive
            .grant_read_branch_for(holder, node)
            .map_err(|error| format!("archive Read grant failed: {error}"))?;
        let branch = self.archive.branch_root(node).ok();
        self.archive_acl_record(
            ArchiveAclSource::Read(source),
            crate::harness::id(holder),
            target,
            crate::history::Verb::Read,
            grant_id,
            branch,
        );
        Ok(())
    }

    /// Reconcile by grant identity, including silent cascades. Removing an
    /// entry cannot orphan its database row: either another recorded source
    /// owns that exact row, or the host revokes it. The unchanged path does
    /// no allocations, handle scans or database reads.
    #[cfg(feature = "sqlite")]
    fn reconcile_archive_reads(&mut self, withdraw_self: Option<Handle>) {
        // Read the live SQL rows (including revocation filtering) once
        // per holder for this pass. The same row must satisfy both legacy
        // adoption and fingerprint matching. Never reuse this snapshot for
        // a later pass, access decision or destructive revoke.
        let mut by_holder = HashMap::<String, Vec<usize>>::new();
        for (index, entry) in self.archive_acl.iter().enumerate() {
            by_holder.entry(entry.holder.clone()).or_default().push(index);
        }
        let mut rows = vec![false; self.archive_acl.len()];
        for (holder, indices) in by_holder {
            let grants = self.archive.live_holder_rows(&holder);
            for index in indices {
                let entry = &mut self.archive_acl[index];
                // The grant id is a primary key. A replacement with the
                // wrong scope or verb cannot satisfy the ledger entry.
                let Ok(pos) = grants.binary_search_by_key(&entry.grant_id, |g| g.id) else {
                    continue;
                };
                let grant = &grants[pos];
                if grant.verb != entry.verb || grant.scope != crate::history::Scope::Branch {
                    continue;
                }
                // Re-adopt a legacy fingerprint only for the saved branch
                // and a whole, host-issued, non-derived grant.
                if entry.branch == Some(grant.node) && grant.fields.is_none()
                    && grant.issuer == "host" && grant.derived_from.is_none()
                {
                    entry.fingerprint = Some(Self::archive_acl_fingerprint(grant));
                }
                rows[index] = entry.fingerprint.as_ref().is_some_and(|fp| {
                    Self::archive_acl_fingerprint_matches(grant, fp, entry.branch)
                });
            }
        }
        let mut lost = Vec::new();
        let mut index = 0usize;
        self.archive_acl.retain(|entry| {
            let row_live = rows[index];
            index += 1;
            let keep = match entry.source {
                ArchiveAclSource::OwnBranch { holder } => {
                    row_live && (entry.verb != crate::history::Verb::Read || withdraw_self != Some(holder))
                }
                ArchiveAclSource::Read(id) => row_live && self.harness.archive_read_live(id)
                    // A terminal/expired/old-generation holder or target is no
                    // longer in service: its delegated archive rows are removed,
                    // not left live for an old principal label to reuse.
                    && self.harness.resolve(&entry.holder).is_ok()
                    && entry.target.is_some_and(|target| self.harness.resolve(&crate::harness::id(target)).ok() == Some(target)),
                ArchiveAclSource::PendingRevoke => false,
            };
            if !keep {
                lost.push(entry.clone());
            }
            keep
        });
        if lost.is_empty() {
            return;
        }
        // SQLite deduplicates grants by branch and holder. Even different
        // targets can share a row, so compare the actual row ids.
        let mut released = HashSet::new();
        for entry in lost {
            let pending_revoke = matches!(entry.source, ArchiveAclSource::PendingRevoke);
            // Never revoke through an id that no longer names the recorded row.
            if !pending_revoke && self.archive_acl_live_row(&entry).is_none() {
                continue;
            }
            if !released.insert(entry.grant_id) {
                continue;
            }
            if self
                .archive_acl
                .iter()
                .any(|other| other.grant_id == entry.grant_id)
            {
                self.archive.mark_failed_read_revoke(entry.grant_id, None);
                continue;
            }
            if self.archive.revoke_read_grant(entry.grant_id).is_err() {
                self.archive.mark_failed_read_revoke(entry.grant_id, Some(&entry.holder));
                // Keep the revocation visible to the next reconciliation if
                // SQLite cannot delete the row (e.g. writer contention).
                self.archive_acl.push(ArchiveAclEntry {
                    source: ArchiveAclSource::PendingRevoke,
                    ..entry.clone()
                });
            } else {
                self.archive.mark_failed_read_revoke(entry.grant_id, None);
            }
            if !matches!(entry.source, ArchiveAclSource::PendingRevoke) {
                if let Some(target) = entry.target {
                    self.archive_acl_lost(&entry.holder, &crate::harness::id(target));
                }
            }
        }
    }

    /// Restore durable revocation intents into this host's `archive_acl`
    /// bookkeeping after a restart. `ArchiveHost::open` already loaded the
    /// fail-closed id blocks into the shared read connections; here each
    /// still-pending intent is retried once and, if the row cannot be
    /// reclaimed yet, remembered as `PendingRevoke` so later reconciliations
    /// keep retrying. Runs before any Trigger is registered.
    #[cfg(feature = "sqlite")]
    fn recover_archive_read_revokes(&mut self) -> Result<(), crate::archive_host::Error> {
        for rev in self.archive.pending_grant_revocations()? {
            self.archive.mark_failed_read_revoke(rev.grant_id, Some(&rev.holder));
            match self.archive.revoke_read_grant(rev.grant_id) {
                Ok(_) => self.archive.mark_failed_read_revoke(rev.grant_id, None),
                Err(_) => {
                    self.archive_acl.push(ArchiveAclEntry {
                        source: ArchiveAclSource::PendingRevoke,
                        holder: rev.holder,
                        target: None,
                        verb: rev.verb,
                        grant_id: rev.grant_id,
                        branch: None,
                        fingerprint: None,
                    });
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "sqlite")]
    fn archive_acl_fingerprint(grant: &crate::history::Grant) -> crate::checkpoint::ArchiveGrantFingerprintCheckpoint {
        crate::checkpoint::ArchiveGrantFingerprintCheckpoint { fields: grant.fields.clone(), issuer: grant.issuer.clone(), at: grant.at, derived_from: grant.derived_from }
    }

    #[cfg(feature = "sqlite")]
    fn archive_acl_fingerprint_matches(grant: &crate::history::Grant, fp: &crate::checkpoint::ArchiveGrantFingerprintCheckpoint, branch: Option<i64>) -> bool {
        if branch.is_some_and(|branch| branch != grant.node) { return false; }
        grant.fields == fp.fields && grant.issuer == fp.issuer && grant.at == fp.at && grant.derived_from == fp.derived_from
    }

    /// The live SQL row named by an ACL ledger entry, only when its full
    /// immutable fingerprint still matches (fields/issuer/at/derived_from and
    /// recorded branch). A reused grant id naming a different row returns None.
    #[cfg(feature = "sqlite")]
    fn archive_acl_live_row(&self, entry: &ArchiveAclEntry) -> Option<crate::history::Grant> {
        let grant = self.archive.live_grant(&entry.holder, entry.grant_id, entry.verb)?;
        let fp = entry.fingerprint.as_ref()?;
        if !Self::archive_acl_fingerprint_matches(&grant, fp, entry.branch) { return None; }
        Some(grant)
    }

    /// Restore-time exact validation for a checkpoint entry before the Host
    /// ledger is installed. None means fingerprint None, invalid/mismatched row
    /// identity, or a successor row: callers treat it as untrusted.
    #[cfg(feature = "sqlite")]
    pub(crate) fn archive_acl_live_row_checkpoint(&self, entry: &crate::checkpoint::ArchiveAclCheckpoint, verb: crate::history::Verb) -> Option<crate::history::Grant> {
        let grant = self.archive.live_grant(&entry.holder, entry.grant_id, verb)?;
        let fp = entry.fingerprint.as_ref()?;
        if !Self::archive_acl_fingerprint_matches(&grant, fp, entry.branch) { return None; }
        Some(grant)
    }

    #[cfg(feature = "sqlite")]
    fn archive_acl_record(
        &mut self,
        source: ArchiveAclSource,
        holder: String,
        target: Handle,
        verb: crate::history::Verb,
        grant_id: i64,
        branch: Option<i64>,
    ) {
        let fingerprint = self.archive.live_grant(&holder, grant_id, verb).map(|g| crate::checkpoint::ArchiveGrantFingerprintCheckpoint {
            fields: g.fields, issuer: g.issuer, at: g.at, derived_from: g.derived_from,
        });
        if let Some(existing) = self
            .archive_acl
            .iter_mut()
            .find(|entry| entry.source == source && entry.verb == verb && entry.grant_id == grant_id)
        {
            if existing.fingerprint.is_none() { existing.fingerprint = fingerprint; }
            if existing.branch.is_none() { existing.branch = branch; }
            return;
        }
        self.archive_acl.push(ArchiveAclEntry {
            source,
            holder,
            target: Some(target),
            verb,
            grant_id,
            branch,
            fingerprint,
        });
    }

    /// Resolve a Trigger id such as `T2` to its current live Handle.
    #[cfg(feature = "sqlite")]
    fn handle_by_label(&self, label: &str) -> Option<Handle> {
        self.live_handles()
            .into_iter()
            .find(|handle| crate::harness::id(*handle) == label)
    }

    /// What losing an archive Read means for everything that caches derived
    /// data: bump the epoch in-flight SQL signal payloads are checked against,
    /// re-baseline the holder's change detector so the revocation is not a
    /// data change, and redact producer-owned Program text of the target.
    #[cfg(feature = "sqlite")]
    fn archive_acl_lost(&mut self, holder: &str, target: &str) {
        self.archive_acl_epoch = self.archive_acl_epoch.wrapping_add(1);
        if let Some(handle) = self.handle_by_label(holder) {
            self.sql_changes.forget_subscriber(handle);
        }
        for output in self.program_output.values_mut() {
            if crate::harness::id(output.producer) == target {
                output.text.clear();
                output.truncated = false;
                output.state = ProgramTextState::Failed("not authorized".to_owned());
            }
        }
    }

    /// Process lost sources before new ones, including a revoke/regrant
    /// in one batch. Only whole use-level model grants can open a branch.
    #[cfg(feature = "sqlite")]
    pub(crate) fn sync_archive_acl(&mut self) {
        self.reconcile_archive_reads(None);
        for event in self.harness.take_harness_events() {
            let crate::harness::HarnessEvent::GrantChanged {
                holder,
                target,
                right,
                level: crate::contract::Level::Use,
                granted: true,
                by,
                ..
            } = event
            else {
                continue;
            };
            if by == "host" || right != "read" {
                continue;
            }
            if let (Ok(reader), Ok(source)) =
                (self.harness.resolve(&holder), self.harness.resolve(&target))
            {
                // A failed grant leaves the reader denied.
                let _ = self.mirror_archive_read(reader, source, "read");
            }
        }
        self.extend_archive_acl_lineage();
    }

    #[cfg(feature = "sqlite")]
    fn target_archive_node(&self, target: Handle) -> Option<i64> {
        let kernel = self.harness.kernel();
        let slot = kernel.slots.get(target.slot())?;
        let node = slot
            .recipe
            .as_ref()
            .and_then(|recipe| self.archive.node_of(&recipe.point))
            .or_else(|| self.archive.head(Some(target)));
        node
    }

    /// Append a Program text chunk to the bounded cache. A new invocation
    /// replaces the source's previous text; bytes beyond the per-source cap
    /// are dropped and marked truncated, and sources beyond the cache cap are
    /// evicted oldest-updated first.
    pub(crate) fn record_program_text(
        &mut self,
        source: String,
        producer: Handle,
        round: RoundId,
        chunk: &str,
        now: u64,
    ) {
        let same_run = self
            .program_output
            .get(&source)
            .is_some_and(|entry| entry.round == round);
        if !same_run {
            if !self.program_output.contains_key(&source)
                && self.program_output.len() >= MAX_PROGRAM_OUTPUT_SOURCES
                && let Some(oldest) = self
                    .program_output
                    .iter()
                    .min_by_key(|(_, entry)| entry.updated_us)
                    .map(|(key, _)| key.clone())
            {
                self.program_output.remove(&oldest);
            }
            self.program_output.insert(
                source.clone(),
                ProgramOutput {
                    text: String::new(),
                    truncated: false,
                    state: ProgramTextState::Ready,
                    producer,
                    round,
                    updated_us: now,
                },
            );
        }
        let Some(entry) = self.program_output.get_mut(&source) else {
            return;
        };
        entry.updated_us = now;
        entry.state = ProgramTextState::Ready;
        let room = MAX_PROGRAM_OUTPUT_BYTES.saturating_sub(entry.text.len());
        if room == 0 {
            if !chunk.is_empty() {
                entry.truncated = true;
            }
            return;
        }
        let mut take = chunk.len().min(room);
        while take > 0 && !chunk.is_char_boundary(take) {
            take -= 1;
        }
        entry.text.push_str(&chunk[..take]);
        if take < chunk.len() {
            entry.truncated = true;
        }
    }

    /// Record the terminal state of a Program invocation: success with no
    /// text is Empty, success with text keeps Ready, and an error replaces
    /// the entry with Failed(reason) without retaining partial old text.
    pub(crate) fn finish_program_text(
        &mut self,
        source: String,
        producer: Handle,
        round: RoundId,
        error: Option<&str>,
        now: u64,
    ) {
        if let Some(reason) = error {
            self.program_output.insert(
                source,
                ProgramOutput {
                    text: String::new(),
                    truncated: false,
                    state: ProgramTextState::Failed(reason.to_owned()),
                    producer,
                    round,
                    updated_us: now,
                },
            );
            return;
        }
        if let Some(entry) = self.program_output.get_mut(&source) {
            if entry.round != round {
                self.program_output.insert(
                    source,
                    ProgramOutput {
                        text: String::new(),
                        truncated: false,
                        state: ProgramTextState::Empty,
                        producer,
                        round,
                        updated_us: now,
                    },
                );
            } else if entry.text.is_empty() {
                entry.state = ProgramTextState::Empty;
            }
            return;
        }
        self.program_output.insert(
            source,
            ProgramOutput {
                text: String::new(),
                truncated: false,
                state: ProgramTextState::Empty,
                producer,
                round,
                updated_us: now,
            },
        );
    }

    /// The Program block text for one round. Distinct, non-leaking states:
    /// not authorized, producer stopped, not wired, empty, failed, or the
    /// bounded ready text with its visible source and truncation marker.
    pub(crate) fn program_block_text(&self, reader: Handle, source: &str) -> String {
        if let Some(entry) = self.program_output.get(source) {
            // Explicit stop clears the text and leaves a tombstone. Revealing
            // that the producer stopped is safe; no old bytes are ever served.
            if matches!(&entry.state, ProgramTextState::Failed(reason) if reason == "producer stopped") {
                return format!("[program {source}] failed: producer stopped");
            }
            let authorized =
                reader == entry.producer || self.harness.has(reader, entry.producer, "read");
            if !authorized {
                return format!("[program {source}] failed: not authorized");
            }
            // A one-shot Program that fired and exhausted normally still owns
            // its text; an explicitly stopped/revoked producer (or a reused
            // slot, state None) does not.
        }
        let installed = source
            .strip_prefix("program:")
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(id, function)| {
                id.parse::<u64>().ok().map(|id| (id, function))
            })
            .is_some_and(|(id, function)| {
                self.programs.get(id).is_some_and(|spec| {
                    spec.entries.iter().any(|entry| entry.name == function)
                })
            });
        if !installed {
            return format!("[program {source}] not-wired: this host has no such program function");
        }
        let Some(entry) = self.program_output.get(source) else {
            return format!("[program {source}] empty");
        };
        match &entry.state {
            ProgramTextState::Failed(reason) => {
                format!("[program {source}] failed: {reason}")
            }
            ProgramTextState::Empty => format!("[program {source}] empty"),
            ProgramTextState::Ready if entry.text.is_empty() => {
                format!("[program {source}] empty")
            }
            ProgramTextState::Ready => {
                let mut out = format!("[program {source}] text:\n{}", entry.text);
                if entry.truncated {
                    out.push_str(&format!(
                        "\n[program {source}] (truncated at {MAX_PROGRAM_OUTPUT_BYTES} bytes)"
                    ));
                }
                out
            }
        }
    }

    /// Round118: when `program_block_text` is rendering an actual cached
    /// Program invocation result (not a static not-wired/denied/definition-absent
    /// diagnostic), return the host-clock instant that result content/status was
    /// last updated (`ProgramOutput.updated_us`, written by the formal runtime
    /// on every accepted chunk and terminal state). Static definitions with no
    /// invocation entry have no age and return None, so they are never aged.
    pub(crate) fn program_block_updated_us(&self, reader: Handle, source: &str) -> Option<u64> {
        let entry = self.program_output.get(source)?;
        if matches!(&entry.state, ProgramTextState::Failed(reason) if reason == "producer stopped") {
            return Some(entry.updated_us);
        }
        let authorized = reader == entry.producer || self.harness.has(reader, entry.producer, "read");
        if !authorized { return None; }
        let installed = source
            .strip_prefix("program:")
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(id, function)| id.parse::<u64>().ok().map(|id| (id, function)))
            .is_some_and(|(id, function)| {
                self.programs.get(id).is_some_and(|spec| spec.entries.iter().any(|entry| entry.name == function))
            });
        if !installed { return None; }
        Some(entry.updated_us)
    }

    /// Carry still-legitimate archive authority onto a branch a restored target
    /// opens later. A branch-scope SQL grant only covers its own lineage, so a
    /// new branch root is unreachable by the old row. This extends the row only
    /// when (a) the exact old SQL row is still live, (b) the Harness permission
    /// source is still live, and (c) the principal still reaches that old branch
    /// under the archive ACL (including clearance). A revoked/expired/old-gen
    /// source is therefore never reissued.
    #[cfg(feature = "sqlite")]
    pub(crate) fn extend_archive_acl_lineage(&mut self) {
        use crate::history::Verb;
        use std::collections::{BTreeSet, HashMap, HashSet};
        if !self.archive.is_wired() { return; }
        let entries = self.archive_acl.clone();
        if entries.is_empty() { return; }
        // Current (node, branch) for target handles that are still in service.
        // A stopped/expired/old-generation handle is deliberately absent.
        let mut targets: HashSet<Handle> = HashSet::new();
        for entry in &entries { if let Some(target) = entry.target { targets.insert(target); } }
        let mut current: HashMap<Handle, (i64, i64)> = HashMap::new();
        for target in targets {
            if self.harness.resolve(&crate::harness::id(target)).ok() != Some(target) { continue; }
            let Some(slot) = self.harness.kernel().slots.get(target.slot()) else { continue; };
            if slot.generation != target.generation { continue; }
            let Some(node) = self.target_archive_node(target) else { continue; };
            let Ok(branch) = self.archive.lineage_root(node) else { continue; };
            current.insert(target, (node, branch));
        }
        // Own-branch grants: only reissue Read+Edit when both were reachable on
        // the exact old branch and the saved/ledgered branch pointer lags.
        let mut own_old: HashMap<Handle, BTreeSet<i64>> = HashMap::new();
        for entry in &entries {
            let ArchiveAclSource::OwnBranch { .. } = &entry.source else { continue; };
            let Some(target) = entry.target else { continue; };
            let Some(&(_, branch)) = current.get(&target) else { continue; };
            if self.archive_grants.get(&target).copied() == Some(branch) { continue; }
            let Some(old_grant) = self.archive_acl_live_row(entry) else { continue; };
            if entry.verb == Verb::Read && old_grant.fields.is_some() { continue; }
            let old = old_grant.node;
            if old == branch { continue; }
            own_old.entry(target).or_default().insert(old);
        }
        for (target, olds) in own_old {
            let Some(&(node, branch)) = current.get(&target) else { continue; };
            let Some(ring) = self.harness.kernel().slots.get(target.slot()).map(|s| s.ring) else { continue; };
            let allowed = olds.iter().any(|old| {
                self.archive.full_read(target, ring, *old)
                    && self.archive.reaches(target, ring, *old, Verb::Edit).unwrap_or(false)
            });
            if !allowed { continue; }
            if let Ok(ids) = self.archive.grant_branch_verbs_for(target, ring, node, &[Verb::Read, Verb::Edit]) {
                for (verb, grant_id) in [Verb::Read, Verb::Edit].into_iter().zip(ids) {
                    self.archive_acl_record(ArchiveAclSource::OwnBranch { holder: target }, crate::harness::id(target).to_owned(), target, verb, grant_id, Some(branch));
                }
                self.archive_owned.insert(target);
                self.archive_grants.insert(target, branch);
            }
        }
        // Delegated whole-branch Read sources: carry the same Harness grant
        // onto the target's new branch, preserving the original holder id and
        // clearance (no field widening, no fresh grant id, no host root).
        for entry in &entries {
            let ArchiveAclSource::Read(source) = &entry.source else { continue; };
            let source = *source;
            if entry.verb != Verb::Read { continue; }
            let Some(target) = entry.target else { continue; };
            let Some(&(node, branch)) = current.get(&target) else { continue; };
            if entry.branch == Some(branch) { continue; }
            let Some(old_grant) = self.archive_acl_live_row(entry) else { continue; };
            // Only the exact recorded whole-field branch row may be carried;
            // a field-restricted successor (even if it reused the id) is never
            // a source for a whole-branch grant.
            if old_grant.fields.is_some() { continue; }
            let old = old_grant.node;
            if old == branch { continue; }
            if !self.harness.archive_read_live(source) { continue; }
            let Ok(reader) = self.harness.resolve(&entry.holder) else { continue; };
            let Some(reader_ring) = self.harness.kernel().slots.get(reader.slot()).filter(|s| s.generation == reader.generation).map(|s| s.ring) else { continue; };
            if !self.archive.full_read(reader, reader_ring, old) { continue; }
            let Ok(grant_id) = self.archive.grant_read_branch_for(reader, node) else { continue; };
            self.archive_acl_record(ArchiveAclSource::Read(source), entry.holder.clone(), target, Verb::Read, grant_id, Some(branch));
            // Normalize a legacy entry to its real old branch so later passes
            // do not need another SQL lookup (and keep it for eventual revoke).
            if entry.branch.is_none() {
                for recorded in &mut self.archive_acl {
                    if recorded.target == Some(target) && recorded.holder == entry.holder && recorded.verb == Verb::Read && recorded.grant_id == entry.grant_id && recorded.branch.is_none() { recorded.branch = Some(old); }
                }
            }
        }
    }
    /// Give each model Trigger read and edit access to its own current branch.
    /// A Trigger is bootstrapped once; when a committed edit opens a new branch
    /// root the grants are extended only if the principal still reaches the
    /// node through the old grants, so an explicit revocation is never undone.
    #[cfg(feature = "sqlite")]
    pub(crate) fn ensure_archive_grants(&mut self) {
        use crate::history::Verb;
        if !self.archive.is_wired() {
            return;
        }
        let candidates: Vec<(Handle, crate::Ring, i64)> = {
            let kernel = self.harness.kernel();
            let archive = &self.archive;
            kernel
                .slots
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    let recipe = slot.recipe.as_ref()?;
                    let node = archive.node_of(&recipe.point)?;
                    Some((
                        Handle {
                            kernel: kernel.id,
                            slot: index,
                            generation: slot.generation,
                        },
                        slot.ring,
                        node,
                    ))
                })
                .filter(|(handle, _, _)| self.archive_owned.contains(handle))
                .collect()
        };
        for (handle, ring, node) in candidates {
            let Ok(branch) = self.archive.lineage_root(node) else {
                continue;
            };
            match self.archive_grants.get(&handle).copied() {
                None => {
                    if let Ok(ids) = self
                        .archive
                        .grant_branch_verbs_for(handle, ring, node, &[Verb::Read, Verb::Edit])
                    {
                        self.archive_grants.insert(handle, branch);
                        for (verb, grant_id) in [Verb::Read, Verb::Edit].into_iter().zip(ids) {
                            self.archive_acl_record(
                                ArchiveAclSource::OwnBranch { holder: handle },
                                crate::harness::id(handle).to_owned(),
                                handle,
                                verb,
                                grant_id,
                                Some(branch),
                            );
                        }
                    }
                }
                Some(previous) if previous != branch => {
                    // A recovery commit can root a fresh branch. Authorization
                    // is checked on the branch the old grants actually cover:
                    // the new node is intentionally not reachable by them yet.
                    let still_allowed = self.archive.full_read(handle, ring, previous)
                        && self.archive.reaches(handle, ring, previous, Verb::Edit).unwrap_or(false);
                    if still_allowed
                        && let Ok(ids) = self
                            .archive
                            .grant_branch_verbs_for(handle, ring, node, &[Verb::Read, Verb::Edit])
                    {
                        for (verb, grant_id) in [Verb::Read, Verb::Edit].into_iter().zip(ids) {
                            self.archive_acl_record(
                                ArchiveAclSource::OwnBranch { holder: handle },
                                crate::harness::id(handle).to_owned(),
                                handle,
                                verb,
                                grant_id,
                                Some(branch),
                            );
                        }
                    }
                    self.archive_grants.insert(handle, branch);
                }
                _ => {}
            }
        }
        // A model-created Trigger is not archive_owned (so it never gets the
        // automatic branch Edit grant above). Its own authored continuation and
        // any trimmed derived root must still be readable by that Trigger; grant
        // only that exact node Read, once per new recipe-point node. Category
        // and clearance masks remain checked at read time.
        let dynamic: Vec<(Handle, i64)> = {
            let kernel = self.harness.kernel();
            kernel
                .slots
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    let recipe = slot.recipe.as_ref()?;
                    let node = self.archive.node_of(&recipe.point)?;
                    Some((Handle { kernel: kernel.id, slot: index, generation: slot.generation }, node))
                })
                .filter(|(handle, _)| !self.archive_owned.contains(handle))
                .collect()
        };
        for (handle, node) in dynamic {
            let Ok(chain) = self.archive.chain(node) else { continue; };
            let holder = crate::harness::id(handle);
            for prefix_node in chain {
                let key = (handle, prefix_node);
                if self.archive_prefix_reads.contains(&key) {
                    continue;
                }
                if self
                    .archive
                    .grant(
                        &crate::history::Principal::host(),
                        &holder,
                        crate::history::Verb::Read,
                        crate::history::Scope::Node,
                        prefix_node,
                        None,
                    )
                    .is_ok()
                {
                    self.archive_prefix_reads.insert(key);
                }
            }
        }
        // P08: carry still-live delegated branch reads onto a new committed
        // archive branch after recovery before stale reads are withdrawn.
        self.extend_archive_acl_lineage();
    }

    /// Subscriptions of every live Trigger's enabled `sql:` input blocks, with
    /// the principal each queries as.
    #[cfg(feature = "sqlite")]
    fn sql_subscriptions(&self) -> Vec<crate::sql_source::Subscription> {
        let kernel = self.harness.kernel();
        let mut subscriptions = Vec::new();
        for (index, slot) in kernel.slots.iter().enumerate() {
            let Some(config) = slot.config.clone() else { continue };
            if !config.lifecycle.enabled {
                continue;
            }
            let handle = Handle { kernel: kernel.id, slot: index, generation: slot.generation };
            let Some(principal) = self.archive.principal_for(handle, slot.ring) else { continue };
            for (position, block) in config.input.blocks.iter().enumerate() {
                if block.enabled
                    && block.kind == crate::contract::config::BlockKind::Sql
                    && block.source.as_deref().is_some_and(|source| source.starts_with("sql:"))
                {
                    subscriptions.push(crate::sql_source::Subscription {
                        subscriber: handle,
                        position: position as u32,
                        config: config.clone(),
                        principal: principal.clone(),
                    });
                }
            }
        }
        subscriptions
    }

    /// The signal name and SQL block source of a live signal-sourced Trigger.
    #[cfg(feature = "sqlite")]
    fn sql_signal_target(&self, handle: Handle, position: u32) -> Option<(String, String)> {
        let slot = self.harness.kernel().slots.get(handle.slot())?;
        if slot.state == crate::State::Vacant || slot.generation != handle.generation {
            return None;
        }
        let config = slot.config.as_ref()?;
        if config.source.kind != crate::contract::config::SourceKind::Signal {
            return None;
        }
        let name = config.source.signal.as_ref()?.name.clone();
        let block = config.input.blocks.get(position as usize)?;
        if !block.enabled || block.kind != crate::contract::config::BlockKind::Sql {
            return None;
        }
        let source = block.source.clone()?;
        source.starts_with("sql:").then_some((name, source))
    }

    /// Re-validate a queued SQL-change signal payload against the current
    /// read-authorization epoch before it is rendered into a model request.
    /// A signal turn can wait in the round table before assembly; if any read
    /// authorization was lost after the payload was emitted, its derived rows
    /// are replaced by the same non-leaking status the SQL block uses.
    #[cfg(feature = "sqlite")]
    pub(crate) fn verify_inflight_signal_payload(&mut self, id: RoundId) {
        let epoch = self.archive_acl_epoch;
        let Some(round) = self.rounds.get_mut(id) else {
            return;
        };
        let Some(turn) = round.turn.as_mut() else {
            return;
        };
        let Some(payload) = turn.signal_payload_mut() else {
            return;
        };
        let Some(recorded) = payload.get("acl_epoch").and_then(serde_json::Value::as_u64) else {
            return;
        };
        if recorded == epoch {
            return;
        }
        if payload
            .get("source")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|source| source.starts_with("sql:"))
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("state".into(), json!("Failed"));
            object.insert("text".into(), json!("[sql] failed: not authorized"));
            object.insert("redacted".into(), json!(true));
            object.insert("acl_epoch".into(), json!(epoch));
        }
    }

    /// Poll SQL block results and wake only the subscribed Trigger whose own
    /// result changed. Failed/NotWired results never emit a signal and never
    /// refresh the successful baseline; each emitted signal carries its own
    /// emission id, trusted source label, result fingerprint and the text at
    /// that archive version. Revocation is rechecked by the poll itself, so a
    /// queued old result is never delivered after the right is withdrawn.
    #[cfg(feature = "sqlite")]
    pub(crate) fn poll_sql_changes(&mut self, now: u64) {
        use crate::sql_source::State;
        if !self.archive.is_wired() {
            return;
        }
        // Fast path: no live Trigger declares an enabled sql: input block, so
        // there is no subscription to evaluate or wake. Avoid the archive ACL
        // reconciliation/lineage SQL queries on every host step in hosts that
        // never use SQL. Grant/revoke reconciliation still runs at the normal
        // step/drive sync points (and on the first poll once a subscription
        // exists); skipping it here can never deliver a derived row because
        // there is no subscriber to deliver to.
        if self.sql_subscriptions().is_empty() {
            self.sql_change_wait = SqlChangeWait::default();
            return;
        }
        // A tg grant/revoke that arrived outside a model round (for example a
        // test or panel calling Harness::tg directly) is applied before any
        // subscription is evaluated.
        self.sync_archive_acl();
        let mut subscriptions = self.sql_subscriptions();
        if self.archive.writes_ready() {
            self.sql_change_wait = SqlChangeWait::default();
        } else {
            // The previous poll only needs the batch it observed. If newer
            // writes are pending, start their poll before delivering signals.
            let wait = &mut self.sql_change_wait;
            if wait.read.is_some() && !self.archive.context_ready(&mut wait.read) {
                return;
            }
            let next = subscriptions.iter().map(|sub| {
                (sub.subscriber, Arc::downgrade(&sub.config))
            }).collect();
            let previous = std::mem::replace(&mut wait.configs, next);
            wait.read = self.archive.begin_context_read();
            // Use only current identities and freshly reconciled grants.
            subscriptions.retain(|sub| {
                previous.get(&sub.subscriber).is_some_and(|config| {
                    config.as_ptr() == Arc::as_ptr(&sub.config)
                })
            });
        }
        if subscriptions.is_empty() {
            return;
        }
        let Some(changes) = self.archive.poll_changes(&mut self.sql_changes, &subscriptions, now) else {
            return;
        };
        for change in changes {
            if !matches!(change.fingerprint.state(), State::Rows | State::Empty) {
                continue;
            }
            let Some((name, source_label)) = self.sql_signal_target(change.subscriber, change.position) else {
                continue;
            };
            self.sql_signal_seq += 1;
            let emission = self.sql_signal_seq;
            let payload = json!({
                "emission": emission,
                "subscriber": crate::harness::id(change.subscriber),
                "source": source_label,
                "position": change.position,
                "state": format!("{:?}", change.fingerprint.state()),
                "fingerprint": change.fingerprint.digest(),
                "version": self.archive.visible_version(),
                // The read-authorization epoch this derived receipt was
                // emitted under. Assembly re-validates it before rendering:
                // a queued signal whose epoch is stale has its cached row
                // text redacted instead of leaking it.
                "acl_epoch": self.archive_acl_epoch,
                "text": change.text.text(),
            });
            let model = self.model_configured();
            let Some(mut turn) = self.harness.kernel_mut().trigger(
                change.subscriber,
                crate::triggers::Event::Signal { name },
                now,
                || model,
            ) else {
                continue;
            };
            crate::signals::attach_payload(&mut turn, None, payload);
            self.dispatch_turn(turn, None, now);
        }
    }

    /// Keep a model round in `Preparing` until the archive writer catches up,
    /// without blocking the scheduler thread or other rounds.
    #[cfg(feature = "sqlite")]
    pub(crate) fn defer_archive_round(&mut self, id: RoundId, now: u64) {
        if !self.archive_waiting.iter().any(|(known, _)| *known == id) {
            self.archive_waiting.push((id, now));
        }
    }

    #[cfg(feature = "sqlite")]
    fn retry_archive_rounds(&mut self, now: u64) {
        if self.archive_waiting.is_empty() {
            return;
        }
        let waiting = std::mem::take(&mut self.archive_waiting);
        for (id, since) in waiting {
            let Some(round) = self.rounds.get_mut(id).filter(|round| !round.ended()) else {
                continue;
            };
            if self.archive.context_ready(&mut round.context_read) {
                llm::start(self, id, now);
            } else if now.saturating_sub(since) >= ARCHIVE_WAIT_TIMEOUT_US {
                self.fail_round(
                    id,
                    "input assembly failed: archive writes are not visible before the deadline",
                    now,
                );
            } else {
                self.archive_waiting.push((id, since));
            }
        }
    }

    /// Restart a stopped writer at a bounded interval whenever this host
    /// still holds an unstamped point, whether or not a SQL round is waiting.
    /// The failed writer never revives by itself; a fresh connection re-enqueues
    /// only points without a storage stamp. A failed attempt is retried after
    /// the same interval, so a transient database fault heals on the host's
    /// clock without busy-spinning.
    #[cfg(feature = "sqlite")]
    fn maintain_archive(&mut self, now: u64) {
        if self.archive.writer_failed()
            && self.archive.has_unwritten()
            && now.saturating_sub(self.archive_last_recovery) >= ARCHIVE_RECOVERY_INTERVAL_US
        {
            self.archive_last_recovery = now;
            self.archive.recover_writer();
        }
    }

    /// Start tracking a round the scheduler emitted. The host keeps the turn
    /// until the round ends.
    pub fn begin_round(&mut self, turn: Turn, now: u64) -> RoundId {
        let source = turn.source();
        let origin = self.pending_round_origin.take();
        let id = self.rounds.begin(turn, now);
        // Capture the event cursor before this round's first event is emitted.
        // ModelRound starts from it instead of scanning the whole bus history.
        let bus_start_seq = self.bus.latest_seq();
        if let Some(round) = self.rounds.get_mut(id) {
            round.bus_start_seq = bus_start_seq;
        }
        if let Some(origin) = origin
            && let Some(round) = self.rounds.get_mut(id)
        {
            round.root_round = origin.root_round;
            round.parent_round = Some(origin.parent_round);
            round.macro_origin = Some(origin.macro_origin);
        }
        if let Some(state) = self.harness.kernel().state(source)
            && let Some(round) = self.rounds.get_mut(id)
        {
            round.version = state.version();
        }
        // The round anchor carries every key the later events join on: the
        // Trigger and generation are the event's `trigger`, the round is its
        // `round`, and the configuration version is captured here at start.
        // `root_round`, `parent_round`, `origin`, `invocation`, `step` and
        // `via` keep macro-spawned program/signal rounds on the same chain.
        let (kind, version, attribution) = self.rounds.get(id).map_or(
            (RoundKind::Program, 0, Value::Null),
            |r| (r.kind, r.version.get(), r.attribution_json()),
        );
        let mut data = json!({"target": kind.as_str(), "version": version});
        if let (Some(target), Some(attribution)) = (data.as_object_mut(), attribution.as_object()) {
            for (key, value) in attribution {
                target.insert(key.clone(), value.clone());
            }
        }
        self.bus.emit(
            now,
            EventKind::RoundStarted,
            Some(source),
            Some(id.get()),
            data,
        );
        id
    }

    pub fn round(&self, id: RoundId) -> Option<&RoundState> {
        self.rounds.get(id)
    }

    pub fn round_mut(&mut self, id: RoundId) -> Option<&mut RoundState> {
        self.rounds.get_mut(id)
    }

    /// Stop tracking a round whose turn the host no longer owns.
    pub fn forget_round(&mut self, id: RoundId) -> Option<RoundState> {
        self.rounds.remove(id)
    }

    /// Return the round's turn to the kernel with a decision and end the
    /// round. Call it once the round's effects have drained.
    pub fn finish_round(&mut self, id: RoundId, decision: Decision, now: u64) -> Outcome {
        let Some(mut round) = self.rounds.remove(id) else {
            return Outcome::Stale;
        };
        self.checkpoint_clear_dispatches_round(id, None);
        // A normally completed round must not leave its held keys/buttons
        // down: release whatever this round still holds (no-op if none).
        let _ = self.bridge.release_for(Some(id), now);
        let outcome = match round.turn.take() {
            Some(turn) => self.harness.kernel_mut().finish(turn, decision),
            None => Outcome::Stale,
        };
        let mut data = json!({"outcome": format!("{outcome:?}")});
        round.attach_audit_effect_ledger(&mut data);
        round.attach_attribution(&mut data);
        self.bus.emit(
            now,
            EventKind::RoundFinished,
            Some(round.source),
            Some(id.get()),
            data,
        );
        self.prune_deferred(now);
        outcome
    }

    /// End a round without a commit: a transport failure, a cancellation or
    /// an emergency stop. The turn is returned as failed, which the kernel
    /// never counts as silence.
    pub fn fail_round(&mut self, id: RoundId, reason: &str, now: u64) {
        self.fail_round_with_payload_budget(id, reason, None, now);
    }

    /// Abort a round because the Host accepted-payload ledger refused its next
    /// model event. The additive `payload_budget` receipt names the bound that
    /// refused; the `reason` text stays exactly the legacy one.
    pub(crate) fn fail_round_with_accepted_payload_refusal(
        &mut self,
        id: RoundId,
        reason: &str,
        refusal: payload_budget::PayloadBudgetRefusal,
        now: u64,
    ) {
        self.fail_round_with_payload_budget(id, reason, Some(refusal), now);
    }

    fn fail_round_with_payload_budget(
        &mut self,
        id: RoundId,
        reason: &str,
        refusal: Option<payload_budget::PayloadBudgetRefusal>,
        now: u64,
    ) {
        // Snapshot the settled ledger while the round still exists; the
        // abort event is emitted after its turn/device cleanup.
        let Some(existing) = self.rounds.get(id) else {
            return;
        };
        let mut data = json!({"reason": reason});
        existing.attach_audit_effect_ledger(&mut data);
        existing.attach_attribution(&mut data);
        if let Some(refusal) = refusal {
            refusal.attach_to(&mut data);
        }
        let Some(mut round) = self.rounds.remove(id) else { return; };
        self.checkpoint_clear_dispatches_round(id, None);
        if let Some(turn) = round.turn.take() {
            self.harness.kernel_mut().fail(turn);
        }
        // A failed round also releases any inputs it still owns.
        let _ = self.bridge.release_for(Some(id), now);
        self.bus.emit(
            now,
            EventKind::RoundAborted,
            Some(round.source),
            Some(id.get()),
            data,
        );
        self.prune_deferred(now);
    }

    /// Commit and dispatch every kernel job that is ready. The device bridge
    /// re-checks permission, freshness and final validation at this point.
    pub fn dispatch_effects(&mut self, now: u64) -> usize {
        if self.voice_stop_pending() {
            self.voice_stop_checkpoint(now);
            return 0;
        }
        // Recompute the declaration installation immediately before the only
        // inline submit path. This catches effective tg edits, copies, a new
        // generation, pause/resume, program revision edits and revocations.
        self.sync_guards(now);
        // Granular device write-ahead: before any ready kernel job can reach
        // the adapter, fsync a pending descriptor for every round with undelivered
        // queued effects. If the durable write fails, fail-stop without sending.
        if !self.checkpoint_device_preflight(now) { return 0; }
        let mut ctx = BridgeContext {
            scene: &self.scene,
            rounds: &mut self.rounds,
            bus: &self.bus,
        };
        // Observe Stop again after write-ahead and inside each final check.
        // Only the Host consumes the latch, after bridge borrows are released.
        let stop = self.config.voice.enabled.then_some(&self.voice_shared.stop_latched);
        let sent = self.bridge.dispatch_interruptible(self.harness.kernel_mut(), now, &mut ctx, stop);
        if self.voice_stop_pending() {
            self.voice_stop_checkpoint(now);
        }
        sent
    }

    /// Settle every device request still in flight as `uncertain`. The
    /// emergency-stop settlement calls this when its bounded wait for receipts
    /// has expired: the request was sent, no receipt arrived, and its outcome
    /// is unknown. Each pending effect gets exactly one terminal event and is
    /// never replayed. Returns how many requests were settled.
    pub fn abandon_pending_effects(&mut self, now: u64, reason: &str) -> usize {
        let mut ctx = BridgeContext {
            scene: &self.scene,
            rounds: &mut self.rounds,
            bus: &self.bus,
        };
        self.bridge
            .abandon_pending(self.harness.kernel_mut(), now, &mut ctx, reason)
    }

    /// Take everything the device has to say and settle the kernel tickets.
    /// The messages come from the device pump, which wakes the loop when they
    /// arrive; the host thread itself never blocks on the device.
    pub fn poll_device(&mut self, now: u64) -> Vec<BridgeEvent> {
        // Drain an already available reply before waiting for the pump
        // thread's wake_poll interval. Inactive hosts keep the old idle bound.
        self.pump.poll_now(now);
        let messages = self.pump.take();
        let mut ctx = BridgeContext {
            scene: &self.scene,
            rounds: &mut self.rounds,
            bus: &self.bus,
        };
        let events = self
            .bridge
            .poll_messages(self.harness.kernel_mut(), now, &mut ctx, messages);
        let mut follow_up = Vec::new();
        for event in &events {
            match event {
                BridgeEvent::Scene(info) => {
                    let initial = !self.scene.observed;
                    if self.scene.observe(info, now) {
                        self.on_scene_changed(now, initial);
                    }
                }
                BridgeEvent::Event(adapter_event) => {
                    let initial = !self.scene.observed;
                    if self.scene.observe_event(adapter_event, now) {
                        self.on_scene_changed(now, initial);
                    }
                    // Real user input from the trusted device link feeds the
                    // glyph overlay of later captures. Recorded after the
                    // scene fold, under the generation the event belongs to.
                    self.preroll
                        .record_device_event(now, self.scene.generation, adapter_event);
                    // Trusted pointer-down/double-click/key/text are visual
                    // anchors: even if the next caption is pixel-static, one
                    // candidate round is requested. Hover/move/scroll/wheel
                    // are not anchors.
                    if adapter_event.kind == adapter::EventKind::UserInput
                        && adapter_event.data.get("input").and_then(serde_json::Value::as_str).is_some_and(|input| {
                            matches!(input, "click" | "pointerdown" | "dblclick" | "doubleclick" | "keydown" | "text" | "input" | "type")
                        })
                    {
                        self.note_change_anchor(now);
                    }
                }
                BridgeEvent::Estop { reason } => follow_up.push(reason.clone()),
                BridgeEvent::Capture { ticket, reply } => {
                    if self.ingest_change_capture(*ticket, reply, now) {
                        // Handled by the local change watcher.
                    } else if self.vision.pending_ticket() == Some(*ticket) {
                        self.ingest_vision_capture(*ticket, reply, now);
                    } else if !self.note_late_vision_ticket(now, *ticket, None) {
                        self.preroll.ingest(*ticket, reply, &self.scene, now, &self.bus);
                    }
                }
                BridgeEvent::Failed { ticket, failure } => {
                    if self.ingest_change_failure(*ticket, &failure.message, now) {
                        // Handled by the local change watcher (failed/stale capture).
                    } else if self.vision.pending_ticket() == Some(*ticket) {
                        self.fail_vision_capture(*ticket, failure, now);
                    } else if self.note_late_candidate_failure(now, *ticket, failure) {
                        // Recorded as candidate late_failure above.
                    } else if self.note_late_vision_ticket(now, *ticket, Some(failure)) {
                        // Recorded as vision late_observation above.
                    } else {
                        // A failed capture is a protocol-valid answer. Settle its
                        // instant as missing so the rest of the window is built.
                        self.preroll
                            .capture_failed(*ticket, &failure.message, now, &self.bus);
                    }
                }
                BridgeEvent::Candidates { ticket, reply } => {
                    self.ingest_candidates(*ticket, reply.clone(), now);
                }
                BridgeEvent::CandidateFailed { ticket, failure } => {
                    if let Some(pending) = self.candidate_feed.pending.take_if(|p| p.ticket == *ticket) {
                        let request = pending.request;
                        self.candidate_feed.stats.last_fetch_us =
                            Some(now.saturating_sub(pending.issued_us));
                        self.candidate_feed.next_due_us = now.saturating_add(
                            self.config.tools.candidates.refresh_ms.saturating_mul(1_000),
                        );
                        self.reject_candidate(
                            now,
                            *ticket,
                            "device_error",
                            format!(
                                "candidates request {request} failed: {} ({})",
                                failure.message, failure.code
                            ),
                        );
                    } else {
                        self.reject_candidate(
                            now,
                            *ticket,
                            "late_failure",
                            format!(
                                "failure for a candidates request that is no longer outstanding: {}",
                                failure.message
                            ),
                        );
                    }
                }
                _ => {}
            }
        }
        for reason in follow_up {
            self.estop(&reason);
        }
        events
    }

    /// Adopt a turn another round produced — a signal delivery or a call —
    /// and run it like any other round.
    fn adopt_turn(&mut self, turn: Turn, now: u64) {
        // One routing path for every turn: the tool-call guard, the
        // `trigger.fired` event and the Kernel Program lane that T04 owns
        // apply to a child of a model round exactly as they apply to a turn
        // the scheduler emitted.
        self.dispatch_turn(turn, None, now);
    }

    /// Deliver one external, signal or condition event to the instances that
    /// subscribe to it. The scheduler still decides whether a round starts;
    /// the host only routes the event and drives what follows.
    pub fn deliver(&mut self, event: impl Into<crate::triggers::Event>, now: u64) -> usize {
        self.now = now;
        // A direct Harness::tg grant/revoke since the last step is mirrored
        // before the first turn is dispatched (deliver/dispatch are public
        // entry points that can start a model round before the next step).
        #[cfg(feature = "sqlite")]
        self.sync_archive_acl();
        if self.estopped.is_some() {
            return 0;
        }
        // A trusted local Stop in the cross-thread mailbox preempts every new
        // delivery/turn before any model or program work starts here.
        self.voice_tick(now);
        if self.estopped.is_some() {
            return 0;
        }
        // A direct deliver may be the first call after a grant or approval was
        // withdrawn; refresh the symbol menus before the kernel snapshots a
        // recipe into the new turn.
        macro_host::refresh_all(self, now);
        let model = self.model_configured();
        let event: crate::triggers::Event = event.into();
        // A delivery on a voice Trigger's external channel is a real speech
        // event observed by the trusted front end: it marks the start of a
        // voice activity span (closed by the next voice event). Other
        // external events are not speech and never create voice glyphs.
        if self.delivers_voice(&event) {
            let generation = self.scene.generation;
            self.preroll.record_voice_activity(generation, now, None);
        }
        let (refused_before, releases) = {
            let kernel = self.harness.kernel();
            (kernel.admission_charges().1, kernel.admission_release_epoch())
        };
        let turns = self.harness.kernel_mut().deliver(event, now, |_handle| model);
        let refusals = self.harness.kernel_mut().take_admission_refusals();
        self.drain_event_notices();
        let started = turns.len();
        let started_handles: Vec<Handle> = turns.iter().map(Turn::source).collect();
        // An event refusal is already a real deferred wait on the delivery
        // instant; do not cause an extra real refusal on the next step.
        self.note_admission(now, refused_before, &started_handles, &refusals, releases);
        self.report_admission(now, refusals);
        for turn in turns {
            self.dispatch_turn(turn, None, now);
        }
        self.drive(now);
        started
    }

    /// Whether this event is delivered to a live Trigger on the voice lane:
    /// an External model Trigger with `rpm_class=voice` whose channel matches.
    fn delivers_voice(&self, event: &crate::triggers::Event) -> bool {
        use crate::contract::config::{RpmClass, SourceKind};
        let channel = match event {
            crate::triggers::Event::External => "*",
            crate::triggers::Event::ExternalChannel { channel } => channel.as_str(),
            _ => return false,
        };
        self.live_handles().into_iter().any(|handle| {
            self.harness.kernel().config(handle).is_some_and(|config| {
                config.limits.budget.rpm_class == RpmClass::Voice
                    && config.source.kind == SourceKind::External
                    && config.source.external.as_ref().is_some_and(|external| {
                        external.channel == channel
                            || external.channel == "*"
                            || external.channel.is_empty()
                    })
            })
        })
    }

    /// Observe one voice activity span from the trusted speech front end.
    /// `at_us` / `until_us` are host monotonic microseconds; `None` until is
    /// an ongoing span. The next event or an explicit end closes it. Like
    /// every media observation this is host input, never reachable from a
    /// page, model stream, SQL row or Program.
    pub fn note_voice_activity(&mut self, at_us: u64, until_us: Option<u64>) {
        let now = self.now;
        let at = at_us.min(now);
        let until = until_us.map(|end| end.clamp(at, now));
        let generation = self.scene.generation;
        self.preroll.record_voice_activity(generation, at, until);
    }

    /// Emergency stop. Three entries reach it: the panel (`POST /estop`), an
    /// adapter `estop` message and the host stop handle. No new round starts
    /// afterwards, every in-flight round is cancelled, the device stops
    /// starting actions and releases held inputs, and nothing that already
    /// happened is replayed.
    ///
    /// Everything the kernel still holds is settled here: queued invocations
    /// are drained and failed, refused invocations are failed, and the kernel
    /// streams of Kernel Program rounds are aborted so that the next step can
    /// collect them. Nothing is dropped with a turn inside it.
    fn voice_ack(ind: &crate::voice::VoiceIndication, kind: crate::voice::VoiceAckKind) -> crate::voice::VoiceAck {
        crate::voice::VoiceAck::new(ind.seq(), ind.utterance_id(), kind)
    }

    fn voice_reject_ack(&mut self, ind: &crate::voice::VoiceIndication, now: u64, code: &str) -> crate::voice::VoiceAck {
        let ack = Self::voice_ack(ind, crate::voice::VoiceAckKind::Rejected).with_reason(code);
        self.bus.emit(now, EventKind::Other("voice.rejected".to_owned()), None, None, json!({
            "seq": ind.seq(), "utterance_id": ind.utterance_id(), "reason": code, "kind": "rejected"
        }));
        ack
    }

    /// Record a successfully accepted/queued/finalized closure and emit the
    /// bounded, transcript-free observation event. A rejected new final is
    /// never marked: closure requires the Host outcome Accepted or Queued.
    fn voice_finalize_ack(&mut self, ind: &crate::voice::VoiceIndication, ack: &crate::voice::VoiceAck, now: u64) {
        use crate::voice::VoiceAckKind;
        if !ind.is_final() || !matches!(ack.kind, VoiceAckKind::Accepted | VoiceAckKind::Queued | VoiceAckKind::Finalized) {
            return;
        }
        let id = ack.utterance_id;
        if !self.voice_state.mark_finalized(id) { return; }
        let from_pending = self.voice_state.pending_of(id).map(|p| (p.text.len(), p.original_bytes, p.truncated));
        let (bytes, original, truncated) = from_pending.unwrap_or((ack.text_bytes.unwrap_or(0), ack.original_bytes.unwrap_or(0), ack.truncated));
        let ack_kind = match ack.kind {
            VoiceAckKind::Finalized => "finalized",
            VoiceAckKind::Accepted => "accepted",
            VoiceAckKind::Queued => "queued",
            _ => "other",
        };
        self.bus.emit(now, EventKind::Other("voice.query.finalized".to_owned()), None, None, json!({
            "seq": ind.seq(), "utterance_id": id, "ack_kind": ack_kind,
            "bytes": bytes, "original_bytes": original, "truncated": truncated,
            "queue_len": self.voice_state.pending_len(),
        }));
    }

    fn voice_owner_check(&self) -> Result<Handle, &'static str> {
        let kernel = self.harness.kernel();
        let Some(owner) = kernel.voice_binding() else { return Err("no_voice_owner"); };
        let Some(config) = kernel.config(owner) else { return Err("no_voice_owner"); };
        if kernel.ring(owner) != Some(Ring::Reactor) { return Err("wrong_ring"); }
        if config.target.kind != TargetKind::Llm { return Err("not_a_model_trigger"); }
        if config.source.kind != crate::contract::config::SourceKind::External { return Err("wrong_source"); }
        let subscribed = config.source.external.as_ref().map_or("", |e| e.channel.as_str());
        if subscribed != self.config.voice.channel && subscribed != "*" && !subscribed.is_empty() {
            return Err("wrong_channel");
        }
        if !kernel.permits(owner, crate::Rights::FIRE) { return Err("no_fire"); }
        if !kernel.permits(owner, crate::Rights::INFERENCE) { return Err("no_inference"); }
        if !kernel.permits(owner, crate::Rights::COMMIT) { return Err("no_commit"); }
        Ok(owner)
    }

    fn voice_clear_state(&mut self) {
        self.voice_state.clear_pending();
        self.voice_rounds.clear();
        self.voice_retry = None;
        self.pending_voice_payload = None;
        self.voice_shared.clear();
    }

    /// Consume the atomic Stop latch and apply the one existing Host::estop.
    /// Returns false when already estopped (still clears the pending queue).
    fn voice_latch_stop(&mut self, now: u64) -> bool {
        if !self.config.voice.enabled {
            self.voice_shared.stop_latched.store(false, Ordering::SeqCst);
            return false;
        }
        if !self.voice_shared.stop_latched.swap(false, Ordering::SeqCst) { return false; }
        self.voice_apply_stop(now, None);
        true
    }

    fn voice_apply_stop(&mut self, now: u64, detail: Option<&str>) -> bool {
        let already = self.estopped.is_some();
        self.voice_shared.stop_latched.store(false, Ordering::SeqCst);
        self.voice_clear_state();
        if already { return false; }
        self.now = now;
        self.estop_with_source(crate::voice::VOICE_STOP_REASON, "voice");
        self.bus.emit(now, EventKind::Other("voice.stopped".to_owned()), None, None, json!({
            "reason": crate::voice::VOICE_STOP_REASON, "detail": detail
        }));
        true
    }

    /// Drains the cross-thread mailbox and atomically latched Stop. Returns true
    /// when a Stop was consumed, so callers can skip all new work in this pass.
    fn voice_consume_control(&mut self, now: u64) -> bool {
        if self.voice_latch_stop(now) {
            return true;
        }
        let indications: Vec<_> = {
            let mut pending = self.voice_shared.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.drain(..).collect()
        };
        for indication in indications {
            if self.estopped.is_some() { break; }
            let _ = self.voice_indication(indication, now);
        }
        false
    }

    fn voice_refusal_code(reason: Refusal) -> &'static str {
        match reason {
            Refusal::Voice => "voice_slots",
            Refusal::VoiceQuota => "voice_rpm",
            Refusal::Clock => "clock",
            Refusal::Concurrency => "concurrency",
            Refusal::Rpm => "rpm",
            Refusal::Boost => "burst",
        }
    }

    fn voice_retry_allowed(&self, now: u64) -> bool {
        if self.voice_state.pending_len() == 0 { return false; }
        let Some(retry) = self.voice_retry else { return true; };
        let kernel = self.harness.kernel();
        if matches!(retry.reason, Some(Refusal::Voice | Refusal::Concurrency | Refusal::Clock))
            && kernel.admission_release_epoch() != retry.release_epoch
        {
            return true;
        }
        if retry.reason == Some(Refusal::Clock) && kernel.admission_clock_is_current(now) {
            return true;
        }
        retry.at.is_some_and(|at| now >= at)
    }

    fn voice_reject_pending_all(&mut self, now: u64, code: &str) -> Option<VoiceAttempt> {
        let pending: Vec<_> = self.voice_state.pending().cloned().collect();
        let first = pending.first().map(|p| p.utterance_id);
        self.voice_state.clear_pending();
        self.voice_retry = None;
        for pending in pending {
            self.bus.emit(now, EventKind::Other("voice.rejected".to_owned()), None, None, json!({
                "seq": pending.seq, "utterance_id": pending.utterance_id, "reason": code, "kind": "rejected"
            }));
        }
        first.map(|_| VoiceAttempt::Rejected { reason: code.to_owned() })
    }

    fn voice_reject_front(&mut self, now: u64, code: &str) -> Option<VoiceAttempt> {
        let pending = self.voice_state.front_pending().cloned()?;
        let _ = self.voice_state.take_pending(pending.utterance_id);
        self.voice_retry = None;
        self.bus.emit(now, EventKind::Other("voice.rejected".to_owned()), None, None, json!({
            "seq": pending.seq, "utterance_id": pending.utterance_id, "reason": code, "kind": "rejected"
        }));
        Some(VoiceAttempt::Rejected { reason: code.to_owned() })
    }

    /// Validate the unique reserved voice owner and try to start its oldest
    /// pending Query through the existing voice admission. Nothing is removed
    /// from the pending queue until an actual turn is emitted.
    fn voice_service_front(&mut self, now: u64) -> Option<VoiceAttempt> {
        if self.estopped.is_some() {
            self.voice_state.clear_pending();
            self.voice_retry = None;
            return None;
        }
        let front = self.voice_state.front_pending().cloned()?;
        let owner = match self.voice_owner_check() {
            Ok(owner) => owner,
            Err(code) => return self.voice_reject_pending_all(now, code),
        };
        let payload = front.payload();
        let model = self.model_configured();
        let delivered = self.harness.kernel_mut().deliver_external_to(
            owner,
            &self.config.voice.channel,
            Some(payload.to_json()),
            now,
            |_handle| model,
        );
        let refusals = self.harness.kernel_mut().take_admission_refusals();
        let turns = match delivered {
            Ok(turns) => turns,
            Err(_) => {
                if !refusals.is_empty() { self.report_admission(now, refusals); }
                return self.voice_reject_front(now, "payload_refused");
            }
        };
        if turns.is_empty() {
            let owner_refusal = refusals.iter().rev().find(|r| r.handle == owner).map(|r| r.reason);
            if !refusals.is_empty() { self.report_admission(now, refusals); }
            if let Some(reason) = owner_refusal {
                let kernel = self.harness.kernel();
                let release_epoch = kernel.admission_release_epoch();
                let at = self.admission_retry_at(now, owner, Some(reason));
                self.voice_retry = Some(VoiceRetry { release_epoch, at, reason: Some(reason) });
                let code = Self::voice_refusal_code(reason);
                self.bus.emit(now, EventKind::Other("voice.queued".to_owned()), Some(owner), None, json!({
                    "seq": front.seq, "utterance_id": front.utterance_id, "reason": code,
                    "queue_len": self.voice_state.pending_len(), "channel": self.config.voice.channel,
                }));
                return Some(VoiceAttempt::Queued { reason: code.to_owned() });
            }
            return self.voice_reject_pending_all(now, "owner_not_fireable");
        }
        let Some(pending) = self.voice_state.take_pending(front.utterance_id) else { return None; };
        let payload = pending.payload();
        let mut round = 0u64;
        for turn in turns {
            self.pending_voice_payload = Some(payload.clone());
            let id = self.dispatch_turn(turn, None, now);
            if self.estopped.is_some() {
                // A voice Stop that arrived during assembly preempted this
                // round before any request was sent. Never map or announce it
                // as a live accepted Query after estop cleared the state.
                return Some(VoiceAttempt::Rejected { reason: "estopped".to_owned() });
            }
            round = id.get();
            self.voice_rounds.insert(pending.utterance_id, id);
        }
        self.voice_retry = None;
        // Only the admitted Query arms a capture. A queued partial or a
        // duplicate cannot fan out, and no voice payload enters the watcher.
        if self.config.capture.change.voice_query_anchor && !self.voice_stop_pending() {
            self.note_change_anchor(now);
        }
        self.bus.emit(now, EventKind::Other("voice.query".to_owned()), Some(owner), Some(round), json!({
            "status": "started", "seq": pending.seq, "utterance_id": pending.utterance_id,
            "round": round, "channel": self.config.voice.channel,
            "bytes": pending.text.len(), "original_bytes": pending.original_bytes,
            "truncated": pending.truncated,
        }));
        Some(VoiceAttempt::Started { round })
    }

    fn voice_service_pending(&mut self, now: u64) {
        if self.voice_state.pending_len() == 0 {
            self.voice_retry = None;
            return;
        }
        if self.voice_commit_in_flight() { return; }
        while self.voice_retry_allowed(now) {
            match self.voice_service_front(now) {
                Some(VoiceAttempt::Started { .. }) if self.voice_state.pending_len() > 0 => continue,
                _ => return,
            }
        }
    }

    fn voice_query(&mut self, ind: &crate::voice::VoiceIndication, now: u64) -> crate::voice::VoiceAck {
        use crate::voice::{QueryAcceptance, VoiceAckKind};
        if self.estopped.is_some() {
            return self.voice_reject_ack(ind, now, "estopped");
        }
        let utid = ind.utterance_id();
        let acceptance = if ind.is_final() {
            self.voice_state.submit_query_final(ind.seq(), utid, ind.text(), ind.confidence(), ind.at_us())
        } else {
            self.voice_state.submit_query(ind.seq(), utid, ind.text(), ind.confidence(), ind.at_us())
        };
        match acceptance {
            Err(error) => self.voice_reject_ack(ind, now, error.code()),
            Ok(QueryAcceptance::Duplicate { .. }) => {
                let mut ack = Self::voice_ack(ind, VoiceAckKind::Duplicate);
                ack.queue_len = self.voice_state.pending_len();
                self.bus.emit(now, EventKind::Other("voice.query.duplicate".to_owned()), None, None, json!({
                    "seq": ind.seq(), "utterance_id": utid, "queue_len": ack.queue_len
                }));
                ack
            }
            Ok(QueryAcceptance::Updated { .. }) => {
                let (bytes, original, truncated) = self.voice_state.pending_of(utid)
                    .map_or((0, 0, false), |p| (p.text.len(), p.original_bytes, p.truncated));
                let kind = if ind.is_final() { VoiceAckKind::Finalized } else { VoiceAckKind::Updated };
                let mut ack = Self::voice_ack(ind, kind);
                ack.queue_len = self.voice_state.pending_len();
                ack.text_bytes = Some(bytes);
                ack.original_bytes = Some(original);
                ack.truncated = truncated;
                if ind.is_final() {
                    self.voice_finalize_ack(ind, &ack, now);
                } else {
                    self.bus.emit(now, EventKind::Other("voice.query.updated".to_owned()), None, None, json!({
                        "seq": ind.seq(), "utterance_id": utid, "bytes": bytes,
                        "original_bytes": original, "truncated": truncated, "queue_len": ack.queue_len
                    }));
                }
                ack
            }
            Ok(QueryAcceptance::New { .. }) => {
                let front = self.voice_state.front_pending().cloned();
                let (bytes, original, truncated) = front.as_ref()
                    .filter(|p| p.utterance_id == utid)
                    .map_or((0, 0, false), |p| (p.text.len(), p.original_bytes, p.truncated));
                if front.as_ref().is_none_or(|p| p.utterance_id != utid) {
                    let reason = self.voice_retry
                        .and_then(|r| r.reason)
                        .map_or("waiting_admission", Self::voice_refusal_code);
                    let mut ack = Self::voice_ack(ind, VoiceAckKind::Queued).with_reason(reason);
                    ack.queue_len = self.voice_state.pending_len();
                    ack.text_bytes = Some(bytes);
                    ack.original_bytes = Some(original);
                    ack.truncated = truncated;
                    self.bus.emit(now, EventKind::Other("voice.queued".to_owned()), None, None, json!({
                        "seq": ind.seq(), "utterance_id": utid, "reason": reason,
                        "queue_len": ack.queue_len, "bytes": bytes, "original_bytes": original,
                        "truncated": truncated,
                    }));
                    self.voice_finalize_ack(ind, &ack, now);
                    return ack;
                }
                if self.voice_commit_in_flight() {
                    let mut ack = Self::voice_ack(ind, VoiceAckKind::Queued).with_reason("voice_commit_pending");
                    ack.queue_len = self.voice_state.pending_len();
                    ack.text_bytes = Some(bytes);
                    ack.original_bytes = Some(original);
                    ack.truncated = truncated;
                    self.bus.emit(now, EventKind::Other("voice.queued".to_owned()), None, None, json!({
                        "seq": ind.seq(), "utterance_id": utid, "reason": "voice_commit_pending",
                        "queue_len": ack.queue_len, "bytes": bytes, "original_bytes": original,
                        "truncated": truncated,
                    }));
                    self.voice_finalize_ack(ind, &ack, now);
                    return ack;
                }
                let attempt = self.voice_service_front(now);
                let mut ack = match attempt {
                    Some(VoiceAttempt::Started { round }) => {
                        let mut ack = Self::voice_ack(ind, VoiceAckKind::Accepted);
                        ack.round = Some(round);
                        ack
                    }
                    Some(VoiceAttempt::Queued { reason }) => Self::voice_ack(ind, VoiceAckKind::Queued).with_reason(reason),
                    Some(VoiceAttempt::Rejected { reason }) => Self::voice_ack(ind, VoiceAckKind::Rejected).with_reason(reason),
                    None => Self::voice_ack(ind, VoiceAckKind::Rejected).with_reason("not_started"),
                };
                ack.queue_len = self.voice_state.pending_len();
                ack.text_bytes = Some(bytes);
                ack.original_bytes = Some(original);
                ack.truncated = truncated;
                self.voice_finalize_ack(ind, &ack, now);
                ack
            }
        }
    }

    fn voice_redirect(&mut self, ind: &crate::voice::VoiceIndication, now: u64, supersedes: &[u64]) -> crate::voice::VoiceAck {
        use crate::voice::VoiceAckKind;
        if self.estopped.is_some() {
            return self.voice_reject_ack(ind, now, "estopped");
        }
        if supersedes.is_empty() {
            return self.voice_reject_ack(ind, now, "empty_supersedes");
        }
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for id in supersedes {
            if seen.insert(*id) { unique.push(*id); }
        }
        let removed = self.voice_state.supersede_pending(&unique);
        if !removed.is_empty() { self.voice_retry = None; }
        // Only voice-origin model rounds that have not ended are candidates.
        // Every other id (unknown, duplicate, other Trigger's round, finished
        // voice round, replayed redirect) is ignored without side effects.
        self.voice_rounds.retain(|_, rid| self.rounds.get(*rid).is_some_and(|r| !r.ended()));
        let mut superseded = removed.clone();
        let mut ignored = Vec::new();
        let mut cancelled_rounds = Vec::new();
        for id in &unique {
            if removed.contains(id) { continue; }
            let Some(rid) = self.voice_rounds.get(id).copied() else { ignored.push(*id); continue; };
            let is_live_voice = self.rounds.get(rid).is_some_and(|r| !r.ended() && r.voice_payload.is_some());
            if !is_live_voice { ignored.push(*id); continue; }
            let in_llm = self.llm_rounds.iter().any(|r| r.id == rid);
            if in_llm {
                llm::cancel_round(self, rid, "voice_redirect", now);
            } else {
                self.fail_round(rid, "voice_redirect", now);
            }
            self.voice_rounds.remove(id);
            superseded.push(*id);
            cancelled_rounds.push(rid.get());
        }
        self.bus.emit(now, EventKind::Other("voice.redirected".to_owned()), None, None, json!({
            "seq": ind.seq(), "utterance_id": ind.utterance_id(),
            "superseded": superseded, "ignored": ignored,
            "cancelled_rounds": cancelled_rounds, "reason": "voice_redirect",
        }));
        let mut ack = Self::voice_ack(ind, VoiceAckKind::Redirected);
        ack.superseded = superseded;
        ack.ignored = ignored;
        ack.queue_len = self.voice_state.pending_len();
        ack
    }

    /// Formal trusted-local voice entry point. Gate/embedder constructs the
    /// indication; model text, a page or a signal payload cannot. Disabled
    /// voice returns a rejected VoiceAck with no events and no effects.
    /// Query starts or queues a voice-origin round; Redirect withdraws only
    /// the named outstanding voice utterances; Stop maps to the existing
    /// Host::estop("voice_stop") with source voice and priority over all work.
    pub fn voice_indication(&mut self, indication: crate::voice::VoiceIndication, now: u64) -> crate::voice::VoiceAck {
        use crate::voice::{VoiceAckKind, VoiceKind};
        self.now = now;
        if !self.config.voice.enabled {
            return Self::voice_ack(&indication, VoiceAckKind::Rejected).with_reason("voice_disabled");
        }
        if let Err(error) = self.voice_state.check_sequence(indication.seq()) {
            return self.voice_reject_ack(&indication, now, error.code());
        }
        self.voice_prune_rounds();
        match indication.kind().clone() {
            VoiceKind::Stop { reason } => {
                let already = self.estopped.is_some();
                self.voice_apply_stop(now, reason.as_deref());
                let kind = if already { VoiceAckKind::AlreadyStopped } else { VoiceAckKind::Stopped };
                let mut ack = Self::voice_ack(&indication, kind).with_reason(crate::voice::VOICE_STOP_REASON);
                ack.queue_len = self.voice_state.pending_len();
                ack
            }
            VoiceKind::Query => self.voice_query(&indication, now),
            VoiceKind::Redirect { supersedes } => self.voice_redirect(&indication, now, &supersedes),
        }
    }

    /// Let the pending Query queue retry at the start of a step or drive. A
    /// voice Stop latch is consumed first and clears the queue through estop.
    fn voice_tick(&mut self, now: u64) {
        if self.voice_consume_control(now) { return; }
        if self.estopped.is_some() { return; }
        self.voice_prune_rounds();
        self.voice_service_pending(now);
    }

    /// Early commit-point check used inside long host phases (model assembly
    /// before any request send, preroll, effect dispatch). Consumes the same
    /// atomic Stop latch and turns it into Host::estop("voice_stop").
    pub(crate) fn voice_stop_checkpoint(&mut self, now: u64) -> bool {
        self.voice_latch_stop(now)
    }

    /// Peek the latch without consuming it. Used by a model start that must
    /// first put a locally-held Turn back into its round so estop can abort it
    /// before the checkpoint consumes the Stop.
    pub(crate) fn voice_stop_pending(&self) -> bool {
        self.config.voice.enabled && self.voice_shared.stop_latched.load(Ordering::SeqCst)
    }

    fn voice_prune_rounds(&mut self) {
        let rounds = &self.rounds;
        self.voice_rounds.retain(|_, id| rounds.get(*id).is_some_and(|round| !round.ended()));
    }

    /// A voice-origin round that has left Streaming but not yet committed still
    /// owns the branch base its successor must read. Pending voice work waits
    /// one pass instead of assembling a new turn against a stale base while
    /// the previous voice answer is Draining/Committing.
    fn voice_commit_in_flight(&self) -> bool {
        self.voice_rounds.values().any(|id| {
            self.llm_rounds.iter().any(|round| round.id == *id
                && matches!(round.state, llm::ModelState::Draining | llm::ModelState::Committing))
        })
    }

    pub fn estop(&mut self, reason: &str) {
        self.estop_with_source(reason, "host");
    }

    fn estop_with_source(&mut self, reason: &str, source: &str) {
        if self.estopped.is_some() {
            return;
        }
        self.estopped = Some(reason.to_owned());
        let now = self.now;
        self.harness
            .kernel_mut()
            .discard_all_pending_events(now, "estopped");
        self.drain_event_notices();
        self.voice_clear_state();
        self.clear_views(now, "host estopped");
        #[cfg(feature = "sqlite")]
        self.archive_waiting.clear();
        // Nothing waits for admission any more.
        self.deferred.clear();
        self.waiting_since.clear();
        self.rounds.cancel_all();
        // A model round keeps its turn inside the kernel stream: it is
        // cancelled here, through its own transport token.
        llm::cancel_all(self, reason, now);
        macro_host::cancel_all(self, reason, now);
        self.bridge.estop(reason, now);
        self.withdraw_candidates(now, "estop");
        self.abandon_candidate_pending();
        self.reset_vision(now, "estop");
        let media_inflight = self.preroll.inflight();
        self.bus
            .emit(now, EventKind::Estop, None, None, json!({
                "reason": reason,
                "source": source,
                "media_inflight": media_inflight,
            }));
        let mut runners = std::mem::take(&mut self.runners);
        for runner in &mut runners {
            runner.cancel_all(self, reason);
        }
        self.runners = runners;
        // Every round still holding a turn is aborted here; the rounds a
        // runner owns are cancelled through its own token and end when the
        // program returns.
        let ids: Vec<RoundId> = self
            .rounds
            .iter()
            .filter(|r| r.turn.is_some())
            .map(|r| r.id)
            .collect();
        for id in ids {
            self.fail_round(id, reason, now);
        }
        // Queued invocations: drain every lane and end the rounds.
        let programs: Vec<u64> = self.queued.iter().map(|(program, _, _, _)| *program).collect();
        for program in programs {
            let dropped = self
                .harness
                .kernel_mut()
                .drain_program(program, |_event| {});
            let _ = dropped;
        }
        for (program, round, event, function) in std::mem::take(&mut self.queued) {
            self.bus.emit(
                now,
                EventKind::ProgramCancelled,
                None,
                Some(round.get()),
                json!({"program": program, "function": function, "event": event, "reason": reason}),
            );
            self.rounds.remove(round);
        }
        // Invocations a full lane refused still hold their turn.
        for (invocation, round, _, _) in std::mem::take(&mut self.retry) {
            let turn = invocation.turn;
            if let Some(state) = self.rounds.get_mut(round) {
                state.turn = Some(turn);
            }
            self.fail_round(round, reason, now);
        }
        self.preroll.clear();
        self.clear_change_watch(now);
        self.stop.wake();
    }

    /// One non-blocking pass of the whole host. Returns how many rounds the
    /// scheduler started. It never sleeps and never waits for a device.
    ///
    /// The scheduler pass repeats for as long as the pass before it left an
    /// item that is due and can start: a round that ended while the host was
    /// driving lifts the in-flight ceiling of its instance or leaves it
    /// waiting for a Grace round. When `step` returns, nothing the scheduler
    /// could start at `now` is left, so `next_wake_us` never has to offer an
    /// instant that has passed.
    pub fn step(&mut self, now: u64) -> usize {
        // A Stop already waiting at entry must not wait for a disk flush.
        if self.voice_stop_pending() {
            self.voice_stop_checkpoint(now);
        }
        self.checkpoint_before_step(now);
        let started = self.step_inner(now);
        self.checkpoint_after_step(now);
        started
    }

    /// Round117 bounded reply-readiness wait. The caller already ingested a
    /// fresh reply and submitted its settled window, or is at the due instant
    /// with an older reply-driven encode still overdue. Tiny jobs keep their
    /// old deterministic fast-finish path; ordinary (e.g. 640x360 raw /
    /// 1280x720 raw+flow) jobs wait only when their OWN Trigger is in `due`
    /// (the exact startable due handles) and their block deadline is due now.
    /// An unrelated slow/large job never blocks a fast due. No spin: the host
    /// blocks on its existing StopHandle notification, which encoder workers
    /// wake when a batch finishes (`StopHandle::wake`), with a single wall
    /// timeout bounded by the budget; Stop/voice-stop also signals that wait.
    /// On expiry pending waited keys are abandoned once with explicit
    /// fail-closed diagnostics; workers continue asynchronously for later.
    fn wait_for_preroll_readiness(&mut self, now: u64, wait_tiny: bool, wait_due_reply: bool, due: &[Handle]) -> bool {
        if !wait_tiny && !wait_due_reply { return false; }
        let budget = self.preroll_reply_readiness_budget;
        let started = Instant::now();
        loop {
            // Read before collecting: a worker finishing between the read and
            // the blocking wait bumps the generation, so the wait cannot be lost.
            let seen = self.stop.generation();
            let mut preroll = std::mem::take(&mut self.preroll);
            preroll.collect_finished(self, now);
            self.preroll = preroll;
            let tiny_pending = wait_tiny && self.preroll.pending_tiny_wait() > 0;
            let reply_pending = wait_due_reply && self.preroll.due_reply_inflight(now, due) > 0;
            if !tiny_pending && !reply_pending { break; }
            let stop_requested = self.stop.is_stopped() || self.estopped.is_some() || self.voice_stop_pending();
            let elapsed = started.elapsed();
            if stop_requested || elapsed >= budget {
                let why = if stop_requested { "interrupted by stop" } else { "bounded wall deadline expired" };
                let mut preroll = std::mem::take(&mut self.preroll);
                let _abandoned = preroll.abandon_readiness_wait(self, now, tiny_pending, reply_pending, due, budget, why);
                self.preroll = preroll;
                if self.stop.is_stopped() && self.estopped.is_none() { self.estop("stop handle"); }
                return self.estopped.is_some();
            }
            // Real blocking wait on the host's notification object (Windows
            // waitable or portable condvar), NOT a busy spin. The worker's
            // existing batch-finish wake, a manual wake, or Stop ends it early.
            self.stop.wait(Some(budget.saturating_sub(elapsed)), seen);
        }
        false
    }

    fn step_inner(&mut self, now: u64) -> usize {
        let repeated_now = self.last_step_now == Some(now);
        self.last_step_now = Some(now);
        self.retry_same_instant = repeated_now;
        self.now = now;
        self.expire_views(now);
        // A tg grant/revoke the Harness recorded since the last pass (for
        // example a direct Harness::tg call between steps) takes effect in the
        // archive ACL before any scheduler work reads it.
        #[cfg(feature = "sqlite")]
        self.sync_archive_acl();
        #[cfg(feature = "sqlite")]
        self.ensure_archive_grants();
        // Voice Stop and the trusted local mailbox are consumed before any new
        // scheduler/model/program/device work. A pending Query can be retried
        // here only after the Stop latch was checked and was not set.
        self.voice_tick(now);
        if self.estopped.is_some() {
            // Still drain already-in-flight device receipts so a Stop that
            // interrupted a draining round settles it once; never start new
            // scheduler/model/program work in this branch.
            self.poll_device(now);
            self.deferred.clear();
            self.drive(now);
            return 0;
        }
        if self.estopped.is_none() {
            // A timer or a queued turn may start before drive(); keep its
            // recipe menu aligned with live grants and approvals.
            macro_host::refresh_all(self, now);
        }
        if self.stop.is_stopped() && self.estopped.is_none() {
            self.estop("stop handle");
        }
        self.poll_device(now);
        if self.estopped.is_some() {
            // An emergency stop settles rounds, invocations and device
            // requests itself. Later steps only collect what it left behind;
            // `drive` plans no capture and publishes no frame in that state.
            self.deferred.clear();
            self.drive(now);
            return 0;
        }
        // A pre-roll block whose encoder job finished since the previous pass
        // must be in `prepared` before the scheduler routes a turn due at
        // this instant. A capture reply drained above can also settle the last
        // ticket of a timed window now: without finishing that fresh window
        // here the scheduler assembles the due round first and `drive()`
        // only later submits it and emits FrameSelected for a request that
        // already degraded to missing. Collection is still result-only for
        // older jobs; only a freshly ingested reply-driven window is submitted
        // and only its tiny encoder jobs are awaited. gc, capture dispatch,
        // planning, timeout settlement and the rest of `PreRoll::poll` still
        // run in `drive()` after configuration events are drained.
        {
            let mut preroll = std::mem::take(&mut self.preroll);
            preroll.collect_finished(self, now);
            // The device drain above may have just settled the last capture
            // ticket of a timed window at this same instant. Submit that ready
            // window here so its encode can become prepared before the
            // scheduler assembles a due round. Tiny jobs preserve their legacy
            // deterministic fast finish. Ordinary reply-driven jobs (Round117)
            // are awaited only when their deadline is due now and a round can
            // start, only within the bounded wall deadline, and fail closed
            // with diagnostics on expiry/stop (see wait_for_preroll_readiness).
            let fresh_reply = preroll.last_ingest_us() == Some(now);
            if fresh_reply {
                preroll.submit_settled_blocks(self, now);
                preroll.collect_finished(self, now);
            }
            let wait_tiny = fresh_reply && preroll.pending_tiny_wait() > 0;
            self.preroll = preroll;
            let due_triggers = self.startable_due_handles(now, &[]);
            let wait_due_reply = self.preroll.due_reply_inflight(now, &due_triggers) > 0;
            if self.wait_for_preroll_readiness(now, wait_tiny, wait_due_reply, &due_triggers) {
                // Stop arrived while the bounded wait was in progress: latch it
                // now and take the same settle-only exit as the entry Stop path.
                self.poll_device(now);
                self.deferred.clear();
                self.drive(now);
                return 0;
            }
        }
        // Change-driven local captures may have finished in poll_device above.
        // Deliver one merged FrameChange summary per subscriber through the
        // normal kernel admission/delivery path before the scheduler pass.
        self.flush_change_events(now);
        // Cold-start protection: while an enabled candidate feed has no first
        // snapshot, periodic LLM triggers stay due but unconsumed for at most
        // tools.candidates.timeout_ms. The first listing is requested by the
        // drive below; as soon as it is published the held triggers start
        // normally with a fresh observation instead of racing it and failing.
        let cold_until = self.candidate_cold_start_until_mut(now);
        let cold_handles = if cold_until.is_some() {
            self.cold_start_periodic_handles()
        } else {
            Vec::new()
        };
        let mut started = 0;
        let mut idle_passes = 0;
        let mut immediate_model_passes = 0u8;
        for _ in 0..STEP_PASSES {
            let mut pass = 0;
            // Voice Stop can arrive from another thread during the previous
            // drive. Consume it before the scheduler offers any new turn.
            self.voice_tick(now);
            if self.estopped.is_some() {
                self.poll_device(now);
                self.drive(now);
                return started;
            }
            // Drop waits a released lane or a changed configuration makes
            // stale before the pass reads them.
            self.prune_deferred(now);
            let releases = self.harness.kernel().admission_release_epoch();
            // Remember what every instance is due at before the scheduler
            // consumes it: a round that starts in this pass was emitted for
            // that deadline, and pre-roll prepared its blocks for it.
            self.due.clear();
            for handle in self.live_handles() {
                if let Some(due) = self.harness.kernel().next_due_us(handle)
                    .or_else(|| self.harness.kernel().pending_event_opportunity_us(handle))
                {
                    self.due.insert(handle, due);
                }
            }
            let model = self.model_configured();
            let refused = self.harness.kernel().admission_charges().1;
            // A handle the admission refused is not offered again before the
            // instant at which it may be tried: the scheduler would only
            // refuse it once more, and a due instant it keeps offering is a
            // due instant it keeps refusing.
            let mut sources = Vec::new();
            let waiting: Vec<Handle> = self
                .deferred
                .iter()
                .filter(|wait| wait.at.is_none_or(|at| at > now))
                .map(|wait| wait.handle)
                .collect();
            if let Ok(turns) = self
                .harness
                .ready_skipping(
                    now,
                    |handle| waiting.contains(&handle) || cold_handles.contains(&handle),
                    |_handle| model,
                )
            {
                self.drain_tick_events();
                self.drain_event_notices();
                for turn in turns {
                    if self.voice_stop_checkpoint(now) || self.estopped.is_some() {
                        self.deferred.clear();
                        self.drive(now);
                        return started + pass;
                    }
                    sources.push(turn.source());
                    let deadline = self.due.get(&turn.source()).copied();
                    self.dispatch_turn(turn, deadline, now);
                    pass += 1;
                }
            }
            let refusals = self.harness.kernel_mut().take_admission_refusals();
            self.note_admission(now, refused, &sources, &refusals, releases);
            self.report_admission(now, refusals);
            self.drive(now);
            started += pass;
            let immediate_models = !self.is_estopped() && llm::all_rounds_immediately_ready(self);
            if self.estopped.is_some() {
                return started;
            }
            let due_now = self.has_startable_due_item_skipping(now, &cold_handles);
            if !due_now {
                // A round that can collect/commit purely internally gets a bounded
                // extra pass in this same host.step; it never asks the caller to
                // wait at now+1us for an internal transition. Every pass still
                // runs the same stop/cancel checks, scheduler and drive stages.
                if immediate_models && immediate_model_passes < 2 {
                    immediate_model_passes += 1;
                    continue;
                }
                return started;
            }
            // Something is due and can start although the scheduler started
            // nothing in this pass. That is the normal case when `drive`
            // changed the state (a round ended and left a Grace round), so
            // the scheduler gets another pass. Only two passes in a row
            // without a start mean a refusal the host cannot explain; then a
            // short bounded backoff applies instead of looping for ever.
            if pass == 0 {
                idle_passes += 1;
                if idle_passes < 2 {
                    continue;
                }
                self.defer_unexplained(now);
                return started;
            }
            idle_passes = 0;
        }
        self.defer_unexplained(now);
        started
    }

    /// Record the instances the admission refused in this pass, with the
    /// instant at which the host tries them again. A refusal leaves a due
    /// instance due, and a due instant that has passed is never offered, so
    /// without this the instance would wait for an unrelated wake.
    fn note_admission(
        &mut self,
        now: u64,
        refused_before: u64,
        started: &[Handle],
        refusals: &[RefusalRecord],
        releases: u64,
    ) {
        // An entry whose instant has come is dropped: the scheduler is offered
        // the handle again in this pass, and a refusal records it anew. An
        // entry that is still waiting keeps its instant.
        self.deferred
            .retain(|wait| wait.at.is_none_or(|at| at > now));
        if self.config.concurrency.admission.is_none() || !self.model_configured() {
            return;
        }
        if self.harness.kernel().admission_charges().1 <= refused_before {
            return;
        }
        let kernel = self.harness.kernel();
        let mut waits = Vec::new();
        for (index, slot) in kernel.slots.iter().enumerate() {
            let handle = Handle {
                kernel: kernel.id,
                slot: index,
                generation: slot.generation,
            };
            if !started.contains(&handle)
                && self.startable_now(slot, handle, now)
                && !self.deferred.iter().any(|known| known.handle == handle)
            {
                // What kind of refusal parked it decides whether a release
                // alone can admit it again. The refusals of this pass are
                // drained by the caller once, before the report is emitted.
                let refusal = refusals
                    .iter()
                    .rev()
                    .find(|record| record.handle == handle)
                    .map(|record| record.reason);
                let at = self.admission_retry_at(now, handle, refusal);
                let version = kernel
                    .state(handle)
                    .map_or(0, |state| state.version().get());
                waits.push(Deferred {
                    handle,
                    at,
                    refusal,
                    releases,
                    version,
                });
            }
        }
        self.deferred.extend(waits);
    }

    /// Whether a parked wait still describes a live item: the same
    /// generation is still in the slot, it is still due and startable, its
    /// configuration version has not changed, and it has not expired. A wait
    /// that fails any of these is stale and must neither park nor wake
    /// anything; the scheduler itself decides what the new state allows.
    fn wait_live(&self, wait: &Deferred, now: u64) -> bool {
        let kernel = self.harness.kernel();
        let Some(slot) = kernel.slots.get(wait.handle.slot()) else {
            return false;
        };
        let current = Handle {
            kernel: kernel.id,
            slot: wait.handle.slot(),
            generation: slot.generation,
        };
        if current != wait.handle {
            return false;
        }
        let expired = match (&slot.config, &slot.schedule) {
            (Some(config), _) => config.limits.expires_at_us.is_some_and(|e| now >= e),
            (None, Some(plan)) => now >= plan.config.expires_us,
            (None, None) => true,
        };
        if expired {
            return false;
        }
        let version = kernel
            .state(wait.handle)
            .map_or(0, |state| state.version().get());
        version == wait.version && self.startable_now(slot, wait.handle, now)
    }

    /// Whether a live wait is still holding its handle out of the scheduler:
    /// its retry instant is in the future (or it has none and waits for a
    /// release), and no lane release has already made it due for a retry.
    fn wait_holds(&self, wait: &Deferred, now: u64, release_epoch: u64) -> bool {
        if !self.wait_live(wait, now) {
            return false;
        }
        if wait.refusal == Some(Refusal::Clock)
            && self.harness.kernel().admission_clock_is_current(now)
        {
            return false;
        }
        if matches!(wait.refusal, Some(Refusal::Concurrency | Refusal::Voice))
            && wait.releases != release_epoch
        {
            return false;
        }
        wait.at.is_none_or(|at| at > now)
    }

    /// Drop the waits that must be offered again or forgotten.
    ///
    /// * A wait refused for want of a concurrency or voice lane is dropped
    ///   once the kernel's release epoch moves past the one recorded with the
    ///   refusal; the next pass offers it again and re-parks it if the lane
    ///   went to another round first.
    /// * A wait whose generation, configuration version, expiry or
    ///   startability changed is stale: it is dropped together with its wait
    ///   start, so a paused, expired, revoked, replaced or rebound Trigger
    ///   cannot revive the old wait or keep an old wake in `next_wake_us`.
    /// * A clock refusal is released as soon as the kernel/admission clock
    ///   has caught up with `now`: it is dropped for the scheduler to retry
    ///   in this pass, keeping its wait start so a new refusal reports the
    ///   whole wait.
    /// * A wait whose retry instant has come is dropped for the scheduler to
    ///   try in this pass; its wait start is kept so a refusal reports the
    ///   whole wait.
    ///
    /// Quota, burst and clock waits that are still live stay parked until
    /// their retry instant or clock recovery. Nothing polls and nothing
    /// clears the table as a whole.
    fn prune_deferred(&mut self, now: u64) {
        let (epoch, clock_current) = {
            let kernel = self.harness.kernel();
            (
                kernel.admission_release_epoch(),
                kernel.admission_clock_is_current(now),
            )
        };
        let mut waits = std::mem::take(&mut self.deferred);
        let mut stale: Vec<Handle> = Vec::new();
        waits.retain(|wait| {
            if !self.wait_live(wait, now) {
                stale.push(wait.handle);
                return false;
            }
            if wait.refusal == Some(Refusal::Clock) && clock_current {
                return false;
            }
            if wait.at.is_some_and(|at| at <= now) {
                return false;
            }
            if matches!(wait.refusal, Some(Refusal::Concurrency | Refusal::Voice))
                && wait.releases != epoch
            {
                return false;
            }
            true
        });
        self.deferred = waits;
        for handle in stale {
            self.waiting_since.remove(&handle);
        }
    }

    /// Report the admission refusals the kernel made since the last report.
    /// A due or queued item the host tries again is a wait, with the time it
    /// has waited since it started waiting; anything else — an external
    /// event, a signal — is denied. Fields follow `docs/OBSERVABILITY.md`.
    fn report_admission(&mut self, now: u64, refusals: Vec<RefusalRecord>) {
        for refusal in refusals {
            let handle = refusal.handle;
            let kernel = self.harness.kernel();
            let pending_since = kernel.pending_event_since_us(handle);
            let pending = pending_since.is_some();
            let due = kernel
                .next_due_us(handle)
                .or_else(|| kernel.pending_event_opportunity_us(handle))
                .filter(|at| *at <= now);
            let queued = kernel.slots.get(handle.slot()).is_some_and(|slot| {
                slot.state == crate::State::PendingGrace || slot.runtime.owed > 0
            });
            let waiting = due.is_some() || queued || pending;
            let data = if waiting {
                // The instant this handle started waiting: its due instant
                // (only when that instant has come), or the first refusal for
                // an item that is queued rather than due. A queued item's
                // next-due value is in the future and says nothing about the
                // wait. A retry that is refused again reports the whole wait.
                let since = *self.waiting_since.entry(handle).or_insert_with(|| {
                    pending_since
                        .or_else(|| self.due.get(&handle).copied().filter(|at| *at <= now))
                        .or(due)
                        .unwrap_or(refusal.at_us)
                });
                json!({
                    "reason": refusal.reason.reason(),
                    "wait": true,
                    "waited_us": now.saturating_sub(since),
                })
            } else {
                json!({"reason": refusal.reason.reason(), "wait": false})
            };
            let kind = if waiting {
                EventKind::AdmissionWait
            } else {
                EventKind::AdmissionDenied
            };
            self.bus.emit(now, kind, Some(handle), None, data);
        }
        // A handle that is no longer waiting forgets when it started. A capped
        // event pending has no global refusal/deferred row yet, so keep its
        // wait start while its pending offer exists.
        let waiting: Vec<Handle> = self.deferred.iter().map(|wait| wait.handle).collect();
        let kernel = self.harness.kernel();
        self.waiting_since.retain(|handle, _| waiting.contains(handle) || kernel.has_pending_event(*handle));
    }

    /// Defer every item that is due and can start: the scheduler refused it
    /// twice in a row and nothing the host knows explains why. The retry is
    /// short (10 ms) on purpose — an unexplained refusal must never park a
    /// Grace round for a whole quota slot — and it is bounded, so a refusal
    /// that never clears costs at most 100 scheduler passes a second.
    fn defer_unexplained(&mut self, now: u64) {
        let at = now.saturating_add(UNEXPLAINED_RETRY_US);
        let (releases, clock_current) = {
            let kernel = self.harness.kernel();
            (
                kernel.admission_release_epoch(),
                kernel.admission_clock_is_current(now),
            )
        };
        let kernel = self.harness.kernel();
        let mut waits = std::mem::take(&mut self.deferred);
        let mut stale: Vec<Handle> = Vec::new();
        // Keep live waits that are parked on a release epoch or a backwards
        // clock: the 10 ms unexplained fallback must not turn them into a
        // poll or rewrite their cause. Only a wait whose retry instant came,
        // a stale handle, a released lane or a recovered clock leaves here.
        waits.retain(|wait| {
            if !self.wait_live(wait, now) {
                stale.push(wait.handle);
                return false;
            }
            if wait.refusal == Some(Refusal::Clock) && clock_current {
                return false;
            }
            if matches!(wait.refusal, Some(Refusal::Concurrency | Refusal::Voice))
                && wait.releases != releases
            {
                return false;
            }
            match wait.at {
                Some(at) => at > now,
                None => true,
            }
        });
        for (index, slot) in kernel.slots.iter().enumerate() {
            let handle = Handle {
                kernel: kernel.id,
                slot: index,
                generation: slot.generation,
            };
            if self.startable_now(slot, handle, now)
                && !waits.iter().any(|known| known.handle == handle)
            {
                waits.push(Deferred {
                    handle,
                    at: Some(at),
                    refusal: None,
                    releases,
                    version: kernel
                        .state(handle)
                        .map_or(0, |state| state.version().get()),
                });
            }
        }
        self.deferred = waits;
        for handle in stale {
            self.waiting_since.remove(&handle);
        }
    }

    /// When a round the admission refused is tried again, by its refusal
    /// reason.
    ///
    /// * Concurrency and voice-slot refusals return `None`: the wait is parked
    ///   on the kernel's release epoch and is offered again only when a lane
    ///   is actually released (or its state changes). It has no quota-slot
    ///   timer, so a long-held slot is not re-refused every second.
    /// * A clock refusal returns `None` too: the wait is parked on the
    ///   kernel/admission clock and is offered again once `now` reaches
    ///   `Kernel::admission_clock_floor_us()` (which `next_wake_us` offers
    ///   while the clock is behind). It has no timer and never polls.
    /// * Rpm, voice-quota and burst refusals use the real refund of the pool
    ///   that refused them (`next_refund_for`), taken exactly when it is
    ///   after `now`: a sub-millisecond refund is not delayed by a 1 ms
    ///   floor; only `now + 1 µs` keeps it strictly in the future. The
    ///   fallback `now + (60 s / base_rpm).clamp(1 ms, 60 s)` applies only
    ///   when that pool has no recorded start.
    /// * A refusal without a matching record uses the earliest pool refund.
    fn admission_retry_at(
        &self,
        now: u64,
        handle: Handle,
        refusal: Option<Refusal>,
    ) -> Option<u64> {
        if matches!(
            refusal,
            Some(Refusal::Concurrency | Refusal::Voice | Refusal::Clock)
        ) {
            return None;
        }
        let base = self
            .config
            .concurrency
            .admission
            .map_or(1, |limits| limits.base_rpm.max(1)) as u64;
        let slot = (60_000_000 / base).clamp(1_000, 60_000_000);
        let fallback = now.saturating_add(slot);
        let refund = self.harness.kernel().admission.as_ref().and_then(|admission| {
            match refusal {
                Some(reason) => admission.next_refund_for(handle, reason),
                None => admission.next_refund(),
            }
        });
        // A recorded refund is the real instant the relevant pool frees a
        // slot: wait for it, not for an earlier synthetic quota slot. The
        // fallback applies only when no start of that pool is recorded, and a
        // sub-millisecond refund is kept exact (the +1 µs only keeps it
        // strictly in the future).
        Some(
            refund
                .filter(|at| *at > now)
                .unwrap_or(fallback)
                .max(now.saturating_add(1)),
        )
    }

    /// Whether the scheduler would start a round of this slot right now: the
    /// item is due and nothing but admission blocks it. The host mirrors the
    /// scheduler's own rules; what admission refuses is tracked in `deferred`.
    fn startable_now(&self, slot: &crate::Slot, handle: Handle, now: u64) -> bool {
        if slot.state == crate::State::Vacant || slot.stopped {
            return false;
        }
        let kernel = self.harness.kernel();
        match (&slot.config, &slot.schedule) {
            (Some(config), _) => {
                if halted(slot) || exhausted(slot) || single_round(slot) {
                    return false;
                }
                if slot.active as u32 >= config.effective_max_inflight() {
                    return false;
                }
                // follow=true is a dependency contract: a periodic Trigger
                // waits for its leader (skip/coalesce/catch-up accounts for
                // the tick) instead of starting a same-base sibling.
                if config.target.kind == TargetKind::Llm
                    && config.context.follow
                    && config.source.kind == crate::contract::config::SourceKind::Periodic
                    && slot.active > 0
                {
                    return false;
                }
                if kernel.target_of(config).is_none() {
                    return false;
                }
                if config.target.kind == TargetKind::Llm && !self.model_configured() {
                    return false;
                }
                match slot.state {
                    crate::State::PendingGrace => true,
                    crate::State::Running => {
                        slot.runtime.owed > 0
                            || kernel.next_due_us(handle).is_some_and(|at| at <= now)
                            || kernel.pending_event_startable(handle, now)
                    }
                    _ => false,
                }
            }
            // A legacy slot: the harness starts a Grace round unless the
            // instance is paused, and a timer that is due.
            (None, Some(plan)) => {
                if slot.paused || slot.awaiting.is_some() {
                    return false;
                }
                if plan.config.target == Target::Llm && !self.model_configured() {
                    return false;
                }
                match slot.state {
                    crate::State::PendingGrace => true,
                    crate::State::Running => kernel.next_due_us(handle).is_some_and(|at| at <= now),
                    _ => false,
                }
            }
            (None, None) => false,
        }
    }

    /// Whether an item is due and can start at `now`, other than the ones the
    /// admission refused. `step` loops until this is false.
    /// Whether an item is due and can start at now. Handles held by the
    /// bounded candidate cold-start grace are skipped: they are due yet
    /// deliberately not consumed, so neither the step loop nor next_wake_us
    /// may spin on them.
    /// Handles whose item is due and startable now (same admission/deferred
    /// rules as the scheduler pass). Round117 uses this exact set to decide
    /// which reply-driven preroll blocks are real dependencies of due rounds.
    fn startable_due_handles(&self, now: u64, skipped: &[Handle]) -> Vec<Handle> {
        let mut due = Vec::new();
        if self.estopped.is_some() { return due; }
        let kernel = self.harness.kernel();
        if now < kernel.clock { return due; }
        let release_epoch = kernel.admission_release_epoch();
        for (index, slot) in kernel.slots.iter().enumerate() {
            let handle = Handle { kernel: kernel.id, slot: index, generation: slot.generation };
            if skipped.contains(&handle) { continue; }
            if self.startable_now(slot, handle, now)
                && !self.deferred.iter().any(|wait| wait.handle == handle && self.wait_holds(wait, now, release_epoch))
            {
                due.push(handle);
            }
        }
        due
    }

    fn has_startable_due_item_skipping(&self, now: u64, skipped: &[Handle]) -> bool {
        !self.startable_due_handles(now, skipped).is_empty()
    }

    /// Everything a step does after the scheduler produced its turns.
    fn drive(&mut self, now: u64) {
        // A trusted local voice Stop or mailbox indication is consumed before
        // any device, model or program work in this pass. A latched Stop calls
        // the existing estop here, so a wake that skipped step still cannot
        // dispatch work.
        self.voice_tick(now);
        let mut settle_only = self.estopped.is_some();
        let mut stopped_now = false;
        // The production candidate feed runs on the host thread: it only
        // schedules/bounds one asynchronous request and swaps validated
        // snapshots; it never waits for the device. Both pumps check estop
        // themselves; skipping them when already stopped makes the priority
        // explicit.
        if !settle_only {
            self.pump_candidates(now);
            self.pump_vision(now);
        }
        // After an emergency stop the pass only settles: no capture is
        // planned, no frame is published, and the device pump stays idle.
        // Archive ACL sync was already performed by the entry point that led
        // here (step_inner/dispatch start); model-triggered grant changes are
        // mirrored again after llm::pump, before runners or device dispatch.
        // Do not repeat the costly SQL reconciliation a second time here.
        #[cfg(feature = "sqlite")]
        self.maintain_archive(now);
        #[cfg(feature = "sqlite")]
        self.retry_archive_rounds(now);
        // Config events invalidate ready blocks. They must be drained while
        // the real pre-roll object is still in place: the pass below takes it
        // out, and an invalidation that landed on the placeholder would be
        // overwritten when the object comes back.
        self.drain_config_events();
        self.expire_views(now);
        if !settle_only {
            self.pump_change_watch(now);
        }
        let mut preroll = std::mem::take(&mut self.preroll);
        if !settle_only {
            if self.voice_stop_checkpoint(now) {
                settle_only = true;
                stopped_now = true;
                preroll.clear();
            } else {
                preroll.plan(self, now);
                if self.voice_stop_checkpoint(now) {
                    settle_only = true;
                    stopped_now = true;
                    preroll.clear();
                } else {
                    preroll.poll(self, now);
                    if self.voice_stop_checkpoint(now) {
                        settle_only = true;
                        stopped_now = true;
                        preroll.clear();
                    }
                }
            }
        }
        if !stopped_now {
            self.retry_lanes(now);
            self.drain_unrouted_programs(now);
        }
        // The model rounds advance here, before the runners and the device
        // bridge: an intent sealed in this step reaches the device in the same
        // step, and a child turn a model round adopts is queued for a runner
        // in the same step as well. Host-bound macro symbols are refreshed
        // before a round is assembled, so a withdrawn approval or grant is
        // never advertised in a new round.
        if !stopped_now {
            macro_host::refresh_all(self, now);
            if self.voice_stop_checkpoint(now) {
                settle_only = true;
                stopped_now = true;
                preroll.clear();
            }
        }
        if !stopped_now {
            llm::pump(self, now);
            // Model rounds executed their tg intents inside the pump. Mirror
            // real grant/revoke events into the archive ACL NOW, before the
            // runners, the same drive's SQL change polling and any later assembly
            // can read old authorization.
            #[cfg(feature = "sqlite")]
            self.sync_archive_acl();
            if self.voice_stop_checkpoint(now) {
                settle_only = true;
                stopped_now = true;
                preroll.clear();
            }
        }
        if !stopped_now {
            macro_host::pump(self, now);
            let mut runners = std::mem::take(&mut self.runners);
            for runner in &mut runners {
                if self.voice_stop_checkpoint(now) {
                    settle_only = true;
                    stopped_now = true;
                    preroll.clear();
                }
                if !stopped_now {
                    runner.poll(self, now);
                }
            }
            self.runners = runners;
            if !stopped_now {
                macro_host::pump(self, now);
                if self.voice_stop_checkpoint(now) {
                    settle_only = true;
                    stopped_now = true;
                    preroll.clear();
                }
            }
        }
        // The final commit point: a Stop that arrived during model streaming,
        // parser work, a runner or a pre-roll preparation must prevent any
        // not-yet-dispatched effect from reaching the device in this pass.
        if !stopped_now {
            if self.voice_stop_checkpoint(now) {
                settle_only = true;
                stopped_now = true;
                preroll.clear();
            }
        }
        if !stopped_now {
            self.dispatch_effects(now);
            if self.voice_stop_checkpoint(now) {
                settle_only = true;
                stopped_now = true;
                preroll.clear();
            }
        }
        if !settle_only && !stopped_now {
            preroll.publish_latest(self);
        }
        self.preroll = preroll;
        if !stopped_now {
            #[cfg(feature = "sqlite")]
            self.poll_sql_changes(now);
        }
        // Model/macro/runtime pumps above may have created or rewritten a
        // frame_change Trigger after the early pump_change_watch pass (dynamic
        // tg new/copy/reincarnate). Reconcile and issue its first local capture
        // in this same drive tail, before deciding whether the pump stays awake.
        if !settle_only {
            self.pump_change_watch(now);
        }
        // Same-instant reply-driven jobs that reached this tail already get
        // their bounded finish chance here too. Tiny blocks preserve the legacy
        // deterministic same-step path. Ordinary blocks (Round117) are awaited
        // only if overdue and a startable round exists, only to the fixed wall
        // deadline, with Stop checks and fail-closed diagnostics. Config-change
        // replays from old timeline frames are excluded by last_ingest_us.
        let retry_fresh = self.retry_same_instant && self.preroll.last_ingest_us() == Some(now);
        let wait_tiny = retry_fresh && self.preroll.pending_tiny_wait() > 0;
        let due_triggers = self.startable_due_handles(now, &[]);
        let wait_due_reply = retry_fresh && self.preroll.due_reply_inflight(now, &due_triggers) > 0;
        self.wait_for_preroll_readiness(now, wait_tiny, wait_due_reply, &due_triggers);
        // The device pump polls only while something is in flight.
        self.pump
            .set_active(!settle_only && (self.bridge.outstanding() > 0 || self.preroll.planned() > 0));
        // A round that ended in this drive may have freed a lane an item is
        // waiting for, or a state change may have made a wait stale; the
        // next pass sees the reconciled table.
        self.prune_deferred(now);
    }

    /// The earliest instant at which the host has something to do *by itself*.
    ///
    /// Only real timers count, and only the ones still in the future: `step`
    /// consumes every item that is due and can advance, and an item that
    /// cannot advance (a blocked Grace round, a round that waits for a device
    /// receipt, a program that will not return) is not offered again. Work
    /// that can only advance through an outside event has no deadline here;
    /// those producers wake the loop through [`Host::wake`]. A host with
    /// nothing due returns `None` and sleeps until it is woken.
    pub fn next_wake_us(&self) -> Option<u64> {
        let mut wake: Option<u64> = None;
        let now = self.now;
        let mut offer = |at: u64| {
            if at > now {
                wake = Some(wake.map_or(at, |due| due.min(at)));
            }
        };
        if let Some(at) = self.scheduler_deadline() {
            offer(at);
        }
        if let Some(at) = self.harness.kernel().next_pending_event_deadline_us() {
            offer(at);
        }
        // `step` consumes what is due and can start. An item that became
        // startable outside a step (`deliver`, `register`, `dispatch`,
        // `signal_tool`) gets the next instant, so that it can never stall
        // behind the filter above.
        let cold_until = self.candidate_cold_start_until(now);
        let cold_handles = if cold_until.is_some() {
            self.cold_start_periodic_handles()
        } else {
            Vec::new()
        };
        if self.has_startable_due_item_skipping(now, &cold_handles) {
            offer(now.saturating_add(1));
        }
        // The bounded grace deadline is the wake that releases held triggers
        // when no initial snapshot arrived at all.
        if let Some(until) = cold_until {
            offer(until);
        }
        #[cfg(feature = "sqlite")]
        if !self.archive_waiting.is_empty() {
            offer(now.saturating_add(ARCHIVE_RETRY_US));
        }
        #[cfg(feature = "sqlite")]
        if self.archive.writer_failed() {
            // A failed writer needs a bounded restart wake even with no round
            // waiting; a healthy in-progress batch needs no host wake by itself.
            // Rounds that must observe visibility keep their own waits below
            // (archive_waiting / a Committing deferred Edit).
            let elapsed = now.saturating_sub(self.archive_last_recovery);
            offer(now.saturating_add(ARCHIVE_RECOVERY_INTERVAL_US.saturating_sub(elapsed).max(1)));
        }
        #[cfg(feature = "sqlite")]
        if self.llm_rounds.iter().any(|round| {
            round.state == llm::ModelState::Committing && !round.deferred.is_empty()
        }) {
            offer(now.saturating_add(ARCHIVE_RETRY_US));
        }
        if let Some(at) = self.preroll.next_wake_us(self) {
            offer(at);
        }
        if let Some(at) = self.change_watch_next_wake(now) {
            offer(at);
        }
        for round in self.rounds.iter() {
            if let Some(at) = round_deadline(round) {
                offer(at);
            }
        }
        for runner in &self.runners {
            if let Some(at) = runner.next_deadline_us() {
                offer(at);
            }
        }
        for (_, _, _, at) in &self.retry {
            offer(*at);
        }
        if self.voice_state.pending_len() > 0 && !self.is_estopped() {
            if self.voice_retry_allowed(now) {
                offer(now.saturating_add(1));
            } else if let Some(retry) = self.voice_retry {
                if let Some(at) = retry.at { offer(at); }
                if retry.reason == Some(Refusal::Clock) {
                    offer(self.harness.kernel().admission_clock_floor_us());
                }
            }
        }
        let release_epoch = self.harness.kernel().admission_release_epoch();
        for wait in &self.deferred {
            if self.wait_holds(wait, now, release_epoch) {
                if let Some(at) = wait.at {
                    offer(at);
                }
                if wait.refusal == Some(Refusal::Clock) {
                    // A Clock wait has no quota timer; its recovery instant
                    // is the latest instant the kernel/admission clocks saw.
                    offer(self.harness.kernel().admission_clock_floor_us());
                }
            }
        }
        // A model round that can advance by itself — a drain that can collect
        // its stream, a commit that can run — gets the next instant. It became
        // advanceable inside the step that ended, and nothing outside the host
        // will wake the loop for it.
        if self
            .llm_rounds
            .iter()
            .any(|round| round.can_advance(self.harness.kernel()))
        {
            offer(now.saturating_add(1));
        }
        if let Some(at) = macro_host::next_wake_us(self, now) {
            offer(at);
        }
        // Production feeds are host-owned timers. The next refresh and the
        // bounded wait of an in-flight request are wake deadlines exactly like
        // model/runner timers: without them Host::run sleeps after the first
        // reply and a healthy candidate snapshot ages out before any call.
        if self.config.tools.enabled
            && !self.is_estopped()
            && !self.bridge.is_closed()
            && self.scene.observed
            && self.scene.viewport.is_some()
        {
            let kernel = self.harness.kernel();
            if self.config.tools.candidates.enabled
                && self
                    .tool_handle(tools::ANY_SIGNAL)
                    .is_some_and(|handle| kernel.permits(handle, crate::Rights::VIEW | crate::Rights::HID))
            {
                let timeout_us = self.config.tools.candidates.timeout_ms.saturating_mul(1_000);
                let at = match &self.candidate_feed.pending {
                    Some(pending) => pending.issued_us.saturating_add(timeout_us),
                    None => self.candidate_feed.next_due_us,
                };
                offer(at.max(now.saturating_add(1)));
            }
            if self.config.tools.vision.enabled
                && self
                    .tool_handle(tools::TRACK_SIGNAL)
                    .is_some_and(|handle| kernel.permits(handle, crate::Rights::VIEW | crate::Rights::HID))
            {
                let timeout_us = self.config.tools.vision.timeout_ms.saturating_mul(1_000);
                if let Some(at) = self.vision.next_wake_us(timeout_us, now) {
                    offer(at);
                }
            }
        }
        if wake.is_none() && self.config.clock.idle_wake_us > 0 {
            wake = Some(self.now.saturating_add(self.config.clock.idle_wake_us));
        }
        wake
    }

    /// The next instant at which the scheduler itself will act: a due timer or
    /// an expiry.
    ///
    /// `Harness::deadline` is not used: it reports the current clock for
    /// every `PendingGrace` instance, including the ones the scheduler will
    /// refuse to start, which would turn a sleeping host into a spin. A Grace
    /// round that can start is consumed by `step` itself.
    fn scheduler_deadline(&self) -> Option<u64> {
        let kernel = self.harness.kernel();
        let now = self.now;
        let mut wake: Option<u64> = None;
        // Only future instants are deadlines here: an overdue item that is
        // parked (a concurrency wait held by its slot, or a deferred quota
        // item) must not hide the next real timer behind its past due time.
        let mut offer = |at: u64| {
            if at > now {
                wake = Some(wake.map_or(at, |due| due.min(at)));
            }
        };
        for (index, slot) in kernel.slots.iter().enumerate() {
            if slot.state == crate::State::Vacant {
                continue;
            }
            let handle = Handle {
                kernel: kernel.id,
                slot: index,
                generation: slot.generation,
            };
            if let Some(at) = kernel.next_due_us(handle) {
                offer(at);
            }
            match (&slot.config, &slot.schedule) {
                (Some(config), _) => {
                    if let Some(expiry) = config.limits.expires_at_us {
                        offer(expiry);
                    }
                }
                (None, Some(plan)) => offer(plan.config.expires_us),
                (None, None) => {}
            }
        }
        wake
    }

    /// Wake a sleeping host from another thread. Every producer that can make
    /// progress outside a timer calls this: a transport event, a panel
    /// request, a program that is not driven by the host.
    pub fn wake(&self) {
        self.stop.wake();
    }

    /// Run until the host's own handle is stopped. The loop waits on its stop
    /// handle — a `DeadlineWait`: a high-resolution waitable timer on Windows,
    /// a condition variable elsewhere — and never spins.
    ///
    /// The generation is read **before** the step: the step is where the host
    /// looks for work, and a wake that lands while it does changes the
    /// generation, so the wait that follows returns at once and the next pass
    /// consumes what arrived. Reading it after the step would let the wake
    /// count as already seen and sleep through it.
    ///
    /// The handle is the host's own (`Host::stop_handle`): the device pump,
    /// the programs, the transport and the panel all wake that one. Passing
    /// an outside handle would detach them.
    pub fn run(&mut self) {
        loop {
            let seen = self.stop.generation();
            let now = self.clock.now_us();
            // A stopped handle is an emergency stop for this host: the step
            // turns it into `estop("stop handle")` and settles what the
            // kernel still holds, so the loop always leaves through a step
            // that stopped the host.
            self.step(now);
            if self.estopped.is_some() {
                break;
            }
            if self.stop.is_stopped() {
                // The stop landed while the step was running, after the step
                // looked at the handle. The next step turns it into the
                // emergency stop it is.
                continue;
            }
            let deadline = self.next_wake_us();
            match deadline {
                Some(at) => {
                    let wait_started = Instant::now();
                    let remaining = at.saturating_sub(self.clock.now_us());
                    if remaining == 0 {
                        // Already due: step immediately instead of entering a
                        // wait with a zero/expired timeout.
                        continue;
                    }
                    // The spin target is the absolute deadline translated into
                    // the same monotonic clock as the wait timeout. Never
                    // "now + spin": if the blocking wait itself returned late,
                    // that would add another full spin window after the due
                    // instant and make M1 worse instead of absorbing timer slack.
                    let spin_target = wait_started + Duration::from_micros(remaining);
                    // Hybrid wait: block on the high-resolution timer/semaphore
                    // until shortly before the deadline, then spin the final
                    // bounded window. Timer completion jitter on loaded
                    // Windows hosts used to add hundreds of microseconds to
                    // every periodic due edge (M1 P99). The spin is bounded to
                    // WAKE_SPIN_MICROS and checks wake/stop on every iteration,
                    // so a notification or Stop is never delayed and this is
                    // not a busy poll for the whole period or for long timers.
                    const WAKE_SPIN_MICROS: u64 = 4_000;
                    let spin = remaining.min(WAKE_SPIN_MICROS);
                    let block_for = remaining - spin;
                    if block_for > 0 {
                        self.stop.wait(Some(Duration::from_micros(block_for)), seen);
                    }
                    // Only spin when the blocking wait was not interrupted and
                    // the handle was not stopped. A wake/stop found here is
                    // handled by the next loop iteration's step (which reads
                    // the generation/stop flag through the existing path).
                    if self.stop.generation() == seen && !self.stop.is_stopped() {
                        while Instant::now() < spin_target {
                            if self.stop.generation() != seen || self.stop.is_stopped() {
                                break;
                            }
                            std::hint::spin_loop();
                        }
                    }
                }
                None => self.stop.wait(None, seen),
            }
        }
    }

    /// Stop every runner and release what it holds.
    pub fn shutdown(&mut self) {
        let mut runners = std::mem::take(&mut self.runners);
        for runner in &mut runners {
            runner.shutdown(self);
        }
        self.runners = runners;
    }

    fn on_scene_changed(&mut self, now: u64, initial_observation: bool) {
        self.bridge.invalidate_candidates(self.scene.epoch);
        self.preroll.invalidate(self.scene.generation, now, &self.bus);
        self.expire_views(now);
        // A different scene identity makes any published candidate snapshot
        // unusable at once: an in-flight lease is refused at final validation
        // and a new call finds no observation. A fresh listing is requested on
        // the next pump pass.
        self.withdraw_candidates(now, "scene changed");
        self.abandon_candidate_pending();
        // The one dynamic target set outlives a viewport/DPR change inside
        // the same scene epoch. Move its bounds and age to the new scene now;
        // its task ledger stays intact, while the withdrawn candidates make
        // every observation fail closed until a matching fresh listing lands.
        if let Some(region) = self.scene.viewport_roi() {
            let max_age_us = self.candidate_max_age_us();
            self.tools.sync_any_set(region, max_age_us);
        }
        self.candidate_feed.next_due_us = now;
        self.reset_vision(now, "scene changed");
        self.reset_change_watch_scene(now, !initial_observation);
        self.harness
            .kernel_mut()
            .discard_all_pending_events(now, "scene_changed");
        self.drain_event_notices();
    }

    /// Drop one outstanding candidates request without its reply: forget its
    /// bridge ticket (so it cannot keep the pump awake or pile up) and count
    /// it under `abandoned`. A later reply for this ticket is still rejected
    /// as `late_observation` by the ticket check in `ingest_candidates`.
    fn abandon_candidate_pending(&mut self) -> Option<PendingCandidateRequest> {
        let pending = self.candidate_feed.pending.take()?;
        self.bridge.forget_candidate_request(pending.ticket);
        const RECENT_ABANDONED: usize = 64;
        if self.candidate_feed.forgotten_tickets.len() >= RECENT_ABANDONED {
            self.candidate_feed.forgotten_tickets.remove(0);
        }
        self.candidate_feed.forgotten_tickets.push(pending.ticket);
        self.candidate_feed.stats.abandoned += 1;
        Some(pending)
    }

    /// Withdraw the published candidate snapshot and record why. Returns true
    /// when there was a snapshot to withdraw.
    fn withdraw_candidates(&mut self, now: u64, reason: &str) -> bool {
        let removed = self
            .tools
            .invalidate_candidates(reason, self.scene.generation);
        if removed {
            self.candidate_feed.stats.invalidated += 1;
            self.candidate_feed.stats.last_invalidated = Some(reason.to_owned());
            self.bus.emit(
                now,
                EventKind::Other("candidate.invalidated".to_owned()),
                None,
                None,
                json!({
                    "reason": reason,
                    "generation": self.scene.generation,
                    "epoch": self.scene.epoch,
                    "revision": self.scene.revision,
                }),
            );
        }
        removed
    }

    fn reject_candidate(
        &mut self,
        now: u64,
        ticket: adapter::Ticket,
        code: &'static str,
        detail: String,
    ) {
        self.candidate_feed.stats.rejected += 1;
        self.candidate_feed.stats.last_reject_code = Some(code);
        self.candidate_feed.stats.last_reject = Some(detail.clone());
        self.bus.emit(
            now,
            EventKind::Other("candidate.rejected".to_owned()),
            None,
            None,
            json!({
                "ticket": ticket.get(),
                "code": code,
                "reason": detail,
            }),
        );
    }

    /// A Failed reply for a candidate request the host already abandoned:
    /// record it as candidate late_failure (never as a pre-roll capture
    /// failure). Returns false when the ticket is not a recently abandoned
    /// candidate request, so genuine capture failures keep their routing.
    fn note_late_candidate_failure(&mut self, now: u64, ticket: adapter::Ticket, failure: &adapter::Failure) -> bool {
        let Some(position) = self.candidate_feed.forgotten_tickets.iter().position(|known| *known == ticket) else {
            return false;
        };
        self.candidate_feed.forgotten_tickets.remove(position);
        self.reject_candidate(
            now,
            ticket,
            "late_failure",
            format!("candidates request failed after it was abandoned: {} ({})", failure.message, failure.code),
        );
        true
    }

    /// True while an enabled candidate feed is still waiting for its first
    /// snapshot and the issuer still has the authority to obtain one.
    fn candidate_cold_start_eligible(&self) -> bool {
        let cfg = self.config.tools.candidates;
        cfg.enabled
            && self.config.tools.enabled
            && !self.is_estopped()
            && !self.bridge.is_closed()
            && self.tools.candidates().is_none()
            && self
                .tool_handle(tools::ANY_SIGNAL)
                .is_some_and(|handle| self.harness.kernel().permits(handle, crate::Rights::VIEW | crate::Rights::HID))
    }

    /// Set the cold-start anchor on the first eligible step and return the end
    /// of the bounded warm-up grace while it is still active. With no initial
    /// snapshot yet, a first model round can only fail its any/track; holding
    /// the periodic fire (not consuming it) until the first listing arrives or
    /// tools.candidates.timeout_ms elapses turns that race into a bounded wait.
    fn candidate_cold_start_until_mut(&mut self, now: u64) -> Option<u64> {
        if !self.candidate_cold_start_eligible() {
            self.candidate_feed.cold_start_since_us = None;
            return None;
        }
        let since = *self.candidate_feed.cold_start_since_us.get_or_insert(now);
        let until = since.saturating_add(self.config.tools.candidates.timeout_ms.saturating_mul(1_000));
        (now < until).then_some(until)
    }

    /// Read-only form for next_wake_us (the anchor is set by step).
    fn candidate_cold_start_until(&self, now: u64) -> Option<u64> {
        if !self.candidate_cold_start_eligible() {
            return None;
        }
        let since = self.candidate_feed.cold_start_since_us?;
        let until = since.saturating_add(self.config.tools.candidates.timeout_ms.saturating_mul(1_000));
        (now < until).then_some(until)
    }

    /// Contract-configured periodic LLM triggers are not offered by the
    /// scheduler during the bounded candidate cold-start grace: their due
    /// instant stays unconsumed, no admission decision and no fire is spent.
    fn cold_start_periodic_handles(&self) -> Vec<Handle> {
        use crate::contract::config::{SourceKind, TargetKind};
        let kernel = self.harness.kernel();
        kernel
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let config = slot.config.as_ref()?;
                (config.source.kind == SourceKind::Periodic
                    && config.target.kind == TargetKind::Llm
                    && slot.state == crate::State::Running)
                    .then_some(Handle {
                        kernel: kernel.id,
                        slot: index,
                        generation: slot.generation,
                    })
            })
            .collect()
    }

    /// One turn of the production candidate feed. Runs on the host thread at
    /// the top of every drive pass, never blocks and never waits for the
    /// device: it schedules at most one asynchronous `candidates` request,
    /// invalidates snapshots that lost their scene/authority/connection, and
    /// enforces the bounded wait for an outstanding request.
    fn pump_candidates(&mut self, now: u64) {
        let cfg = self.config.tools.candidates;
        if !(cfg.enabled && self.config.tools.enabled) {
            return;
        }
        let interval_us = cfg.refresh_ms.saturating_mul(1_000);
        let timeout_us = cfg.timeout_ms.saturating_mul(1_000);
        // The candidate feed is scoped to the any tool Trigger: it is the
        // producer whose VIEW/HID authorizes the listing. If those rights are
        // gone, or the device is gone/estopped, no snapshot may be reused.
        let issuer = self.tool_handle(tools::ANY_SIGNAL);
        let authorized = issuer
            .is_some_and(|handle| self.harness.kernel().permits(handle, crate::Rights::VIEW | crate::Rights::HID));
        let connected = !self.is_estopped() && !self.bridge.is_closed();
        if !authorized || !connected {
            let reason = if connected {
                "candidate issuer lost view or hid"
            } else {
                "device disconnected"
            };
            self.withdraw_candidates(now, reason);
            self.abandon_candidate_pending();
            return;
        }
        let Some(viewport) = self.scene.viewport else {
            self.withdraw_candidates(now, "scene has no viewport");
            self.abandon_candidate_pending();
            return;
        };
        if !self.scene.observed {
            self.withdraw_candidates(now, "scene is not observed");
            self.abandon_candidate_pending();
            return;
        }
        let key = CandidateSceneKey::of(&self.scene);
        if self.candidate_feed.last_scene_key.as_ref() != Some(&key) {
            let first = self.candidate_feed.last_scene_key.is_none();
            if !first {
                self.withdraw_candidates(now, "scene or revision changed");
                self.abandon_candidate_pending();
            }
            self.candidate_feed.last_scene_key = Some(key);
            self.candidate_feed.next_due_us = now;
        }
        // Bounded wait: one outstanding request may not sit forever. After
        // timeout_ms it is abandoned; a late reply for its ticket is rejected
        // as late and cannot replace whatever a newer request publishes.
        let expired = self
            .candidate_feed
            .pending
            .as_ref()
            .filter(|pending| now.saturating_sub(pending.issued_us) >= timeout_us)
            .map(|pending| (pending.request, pending.ticket, now.saturating_sub(pending.issued_us)));
        if let Some((request, ticket, waited)) = expired {
            self.abandon_candidate_pending();
            self.reject_candidate(
                now,
                ticket,
                "timeout",
                format!(
                    "candidates request {request} waited {waited} us for a {timeout_us} us bound"
                ),
            );
            self.candidate_feed.next_due_us = now;
            if let Some(snapshot) = self.tools.candidates()
                && now.saturating_sub(snapshot.captured_us) > cfg.max_age_ms.saturating_mul(1_000)
            {
                self.withdraw_candidates(now, "candidate refresh timed out and old snapshot expired");
            }
        }
        if self.candidate_feed.pending.is_some() || now < self.candidate_feed.next_due_us {
            return;
        }
        let (roi_request, actual_clip) = match cfg.roi {
            None => (
                None,
                adapter::Rect {
                    x: 0,
                    y: 0,
                    width: viewport.w,
                    height: viewport.h,
                },
            ),
            Some(roi) => {
                let rect = roi.to_adapter();
                let inside = rect.x >= 0
                    && rect.y >= 0
                    && rect.width > 0
                    && rect.height > 0
                    && i64::from(rect.x) + i64::from(rect.width) <= i64::from(viewport.w)
                    && i64::from(rect.y) + i64::from(rect.height) <= i64::from(viewport.h);
                if !inside {
                    if self.candidate_feed.stats.last_reject_code != Some("roi_outside_viewport") {
                        self.reject_candidate(
                            now,
                            adapter::Ticket::new(0),
                            "roi_outside_viewport",
                            format!(
                                "tools.candidates.roi {},{} {}x{} lies outside the {}x{} viewport",
                                rect.x, rect.y, rect.width, rect.height, viewport.w, viewport.h
                            ),
                        );
                    }
                    self.candidate_feed.next_due_us = now.saturating_add(interval_us);
                    return;
                }
                (Some(rect), rect)
            }
        };
        self.candidate_feed.request_seq = self.candidate_feed.request_seq.saturating_add(1);
        let request = self.candidate_feed.request_seq;
        let ticket = self.bridge.request_candidates(roi_request, now);
        self.candidate_feed.pending = Some(PendingCandidateRequest {
            ticket,
            request,
            epoch: self.scene.epoch,
            revision: self.scene.revision,
            generation: self.scene.generation,
            viewport: adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: actual_clip,
            issued_us: now,
            issuer,
        });
        self.candidate_feed.next_due_us = now.saturating_add(interval_us);
        self.candidate_feed.stats.requests += 1;
        self.candidate_feed.stats.last_request = Some(request);
        self.candidate_feed.stats.last_request_us = Some(now);
        self.bus.emit(
            now,
            EventKind::Other("candidate.requested".to_owned()),
            None,
            None,
            json!({
                "request": request,
                "ticket": ticket.get(),
                "epoch": self.scene.epoch,
                "revision": self.scene.revision,
                "dpr": self.scene.dpr(),
                "viewport": {"w": viewport.w, "h": viewport.h, "dpr": viewport.dpr},
                "roi": {"x": actual_clip.x, "y": actual_clip.y, "width": actual_clip.width, "height": actual_clip.height},
            }),
        );
    }

    /// Fold one `candidates` reply from the device. The reply is accepted only
    /// when it answers the one outstanding request and every stated fact still
    /// matches the host's current scene: epoch, revision, viewport/DPR, the
    /// exact rectangle that was requested and a capture no older than
    /// max_age. Accepted items are validated and published atomically; a
    /// rejected reply never changes the current snapshot.
    fn ingest_candidates(&mut self, ticket: adapter::Ticket, reply: adapter::CandidateReply, now: u64) {
        let cfg = self.config.tools.candidates;
        if !(cfg.enabled && self.config.tools.enabled) {
            return;
        }
        self.candidate_feed.forgotten_tickets.retain(|known| *known != ticket);
        self.candidate_feed.stats.answers += 1;
        self.candidate_feed.stats.last_answer_us = Some(now);
        let Some(pending) = self.candidate_feed.pending.take_if(|p| p.ticket == ticket) else {
            self.reject_candidate(
                now,
                ticket,
                "late_observation",
                "candidates reply does not answer the outstanding request (late or superseded)".to_owned(),
            );
            return;
        };
        self.candidate_feed.stats.last_fetch_us = Some(now.saturating_sub(pending.issued_us));
        let interval_us = cfg.refresh_ms.saturating_mul(1_000);
        let timeout_us = cfg.timeout_ms.saturating_mul(1_000);
        let max_age_us = cfg.max_age_ms.saturating_mul(1_000);
        let reject = |host: &mut Self, code: &'static str, detail: String| {
            host.candidate_feed.next_due_us = now.saturating_add(interval_us);
            host.reject_candidate(now, ticket, code, detail);
        };
        if now.saturating_sub(pending.issued_us) >= timeout_us {
            reject(
                self,
                "timeout",
                format!("reply arrived after the {} us bounded wait", timeout_us),
            );
            return;
        }
        let Some(meta) = reply.scene.clone() else {
            reject(
                self,
                "metadata_missing",
                "candidates reply has no scene metadata (epoch/revision/captured_ns/viewport)".to_owned(),
            );
            return;
        };
        let (current_epoch, current_revision, current_generation) =
            (self.scene.epoch, self.scene.revision, self.scene.generation);
        let current_viewport = self.scene.viewport.map(|v| adapter::Viewport { w: v.w, h: v.h, dpr: v.dpr });
        if pending.generation != current_generation
            || pending.epoch != current_epoch
            || pending.revision != current_revision
            || current_viewport != Some(pending.viewport)
        {
            reject(
                self,
                "scene_changed",
                "the scene moved while the candidates request was outstanding".to_owned(),
            );
            return;
        }
        if meta.epoch != current_epoch {
            reject(
                self,
                "bad_epoch",
                format!("reply epoch {} does not match the current epoch {current_epoch}", meta.epoch),
            );
            return;
        }
        if meta.revision != current_revision {
            reject(
                self,
                "stale_revision",
                format!("reply revision {} is not the current revision {current_revision}", meta.revision),
            );
            return;
        }
        if Some(meta.viewport) != current_viewport
            || meta.viewport.w != pending.viewport.w
            || meta.viewport.h != pending.viewport.h
            || meta.viewport.dpr.to_bits() != pending.viewport.dpr.to_bits()
        {
            reject(
                self,
                "viewport_mismatch",
                format!(
                    "reply viewport {}x{}@{} differs from the current/requested viewport {}x{}@{}",
                    meta.viewport.w, meta.viewport.h, meta.viewport.dpr,
                    pending.viewport.w, pending.viewport.h, pending.viewport.dpr
                ),
            );
            return;
        }
        let full = adapter::Rect {
            x: 0,
            y: 0,
            width: meta.viewport.w,
            height: meta.viewport.h,
        };
        let listed = meta.roi.unwrap_or(full);
        if listed != pending.roi {
            reject(
                self,
                "roi_mismatch",
                format!(
                    "reply listed rectangle {},{} {}x{} is not the requested {},{} {}x{}",
                    listed.x, listed.y, listed.width, listed.height,
                    pending.roi.x, pending.roi.y, pending.roi.width, pending.roi.height
                ),
            );
            return;
        }
        if meta.captured_us > now {
            reject(
                self,
                "capture_in_future",
                format!("capture time {} is later than host now {now}", meta.captured_us),
            );
            return;
        }
        let age = now.saturating_sub(meta.captured_us);
        if age > max_age_us {
            reject(
                self,
                "capture_expired",
                format!("candidate capture is {age} us old, above max_age {max_age_us} us"),
            );
            return;
        }
        let observation = tools::CandidateObservation {
            items: reply.items,
            namespace: ADAPTER_CANDIDATE_NAMESPACE,
            epoch: meta.epoch,
            revision: meta.revision,
            captured_us: meta.captured_us,
            dpr: meta.viewport.dpr,
            viewport: meta.viewport,
            roi: Some(listed),
            request: pending.request,
            generation: pending.generation,
            issuer: pending.issuer,
            required: crate::Rights::VIEW | crate::Rights::HID,
            origin: tools::CandidateOrigin::AdapterDom,
        };
        match self.tools.publish_candidates(&observation) {
            Ok(version) => {
                self.candidate_feed.stats.published += 1;
                self.candidate_feed.stats.last_version = Some(version);
                self.candidate_feed.stats.last_publish_us = Some(now);
                self.candidate_feed.stats.last_captured_us = Some(meta.captured_us);
                self.candidate_feed.stats.last_age_us = Some(age);
                self.candidate_feed.stats.last_count = observation.items.len();
                self.candidate_feed.stats.last_epoch = Some(meta.epoch);
                self.candidate_feed.stats.last_revision = Some(meta.revision);
                self.candidate_feed.stats.last_dpr = Some(meta.viewport.dpr);
                self.candidate_feed.stats.last_roi = Some(listed);
                self.candidate_feed.next_due_us = now.saturating_add(interval_us);
                self.bus.emit(
                    now,
                    EventKind::Other("candidate.published".to_owned()),
                    pending.issuer,
                    None,
                    json!({
                        "request": pending.request,
                        "ticket": ticket.get(),
                        "version": version,
                        "count": observation.items.len(),
                        "epoch": meta.epoch,
                        "revision": meta.revision,
                        "dpr": meta.viewport.dpr,
                        "captured_us": meta.captured_us,
                        "age_us": age,
                        "fetch_us": now.saturating_sub(pending.issued_us),
                        "roi": {"x": listed.x, "y": listed.y, "width": listed.width, "height": listed.height},
                        "origin": observation.origin.name(),
                        "namespace": ADAPTER_CANDIDATE_NAMESPACE,
                    }),
                );
            }
            Err(error) => {
                self.candidate_feed.next_due_us = now.saturating_add(interval_us);
                self.reject_candidate(now, ticket, error.code(), error.detail());
            }
        }
    }

    /// Hand a model round the capture blocks pre-roll prepared for it.
    ///
    /// Pre-roll keys a block by trigger, configuration version, deadline and
    /// feed, and hands it out once. The round's own store is what its assembly
    /// reads; the host-wide store stays what a caller stages by hand. A block
    /// of another Trigger, another version or another deadline never reaches
    /// the round.
    /// Hand a model round the capture blocks prepared for it, or sample the
    /// shared timeline for feeds that have no prepared block: every
    /// non-preroll window and every event-driven round without a deadline.
    ///
    /// Pre-roll keys a block by trigger, configuration version, deadline and
    /// feed, and hands it out once. A round with a timer deadline takes that
    /// block when it exists; otherwise the feed is sampled at its anchor (the
    /// deadline, or the firing instant for an event round) from the shared
    /// timeline. A block of another Trigger, another version or another
    /// deadline never reaches the round.
    /// Rewrite this round's own recipe copy: configured capture feeds are
    /// replaced by the ephemeral view feed. The slot's bound recipe and every
    /// other round keep theirs.
    fn install_view_recipe(&mut self, id: RoundId) {
        let Some(view) = self.rounds.get(id).and_then(|state| state.view.clone()) else {
            return;
        };
        let pre_roll_us = view
            .spec
            .feed
            .window
            .preroll_ms
            .unwrap_or(0)
            .saturating_mul(1_000);
        if let Some(turn) = self.rounds.get_mut(id).and_then(|state| state.turn.as_mut())
            && let Some(recipe) = turn.recipe.as_mut()
        {
            Arc::make_mut(recipe).replace_capture_feeds_with_view(pre_roll_us);
        }
    }

    fn deliver_prepared(&mut self, id: RoundId, now: u64) {        let Some(state) = self.rounds.get(id) else {
            return;
        };
        let deadline = state.deadline_us;
        // The instant the Trigger event belongs to: the scheduled deadline for
        // a timer round, the firing instant otherwise. `sample_at=event` and
        // `sample_at=history` anchor their sampling here instead of at the
        // moment the request is assembled.
        let event_us = deadline.unwrap_or(state.fired_us);
        let Some(config) = state.config.clone() else {
            return;
        };
        let (source, version) = (state.source, state.version);
        // A view armed by an earlier round belongs to exactly this Trigger and
        // this configuration version. Taking it is the only way a round gets a
        // view; while one is attached the configured capture feeds are not
        // prepared or delivered at all, so there is no silent old-recipe image.
        let view = self.take_view_for_round(source, version.get(), id, now);
        if let Some(state) = self.rounds.get_mut(id) {
            state.view = view.clone();
        }
        let feeds: Vec<crate::contract::config::FeedSpec> = match &view {
            Some(view) => vec![view.spec.feed.clone()],
            None => config.capture.feeds.clone(),
        };
        let view_active = view.is_some();
        let source_label = self.trigger_label(source);
        let viewport = self.scene.viewport_roi();
        let mut preroll = std::mem::take(&mut self.preroll);
        let mut delivered = assembly::PreparedInputs::new();
        let mut reports = Vec::new();
        for feed in &feeds {
            // `input.blocks[*].sample_at` of the enabled image/video block that
            // refers to this capture feed decides when this feed is sampled.
            // A conflicting second value on the same feed is refused by
            // `contract::validate` at configuration time.
            let sample_at = feed_sample_at(&config, feed.id);
            // What `now` the sampler sees: `event` pins it to the event
            // instant, so even a `latest` window cannot pick a frame newer
            // than the event. `latest` and `history` read up to the assembly
            // instant.
            let sample_now = if sample_at == SampleAt::Event { event_us } else { now };
            let block = if sample_at == SampleAt::Reference {
                // A reference is an explicitly supplied resource: only a
                // trusted staged block (RoundInputs) can fill it. Never fall
                // back to sampling a fresh window behind the caller's back.
                None
            } else if let Some(deadline) = deadline {
                let request = preroll::BlockRequest {
                    trigger: source,
                    version: version.get(),
                    deadline_us: deadline,
                    feed_id: feed.id.to_string(),
                    geometry: preroll::feed_geometry(feed).or(viewport),
                    // A block whose frames carry no device-reported geometry is
                    // not handed to a round that expects a region.
                    allow_unknown_geometry: false,
                };
                match preroll.take(self.harness.kernel(), &request, now, &self.bus) {
                    Some(block) => Some(block),
                    // A timed pre-roll window keeps its own contract: without
                    // its prepared block the round degrades and names the
                    // missing feed instead of preparing a new image at fire
                    // time. Other windows (latest/at_ms/range_ms) sample the
                    // shared timeline at the deadline.
                    None if matches!(
                        &feed.window,
                        crate::contract::config::FeedWindow {
                            preroll_ms: Some(_),
                            fps: Some(_),
                            ..
                        }
                    ) =>
                    {
                        None
                    }
                    // `latest` samples as of the request (`now`): its window is
                    // moved forward to the assembly instant. `event` and
                    // `history` stay anchored at the event instant.
                    None => {
                        let (anchor, live_now) = if sample_at == SampleAt::Latest {
                            (now, now)
                        } else {
                            (event_us, sample_now)
                        };
                        preroll.deliver_live(self, source, version.get(), feed, anchor, live_now)
                    }
                }
            } else {
                // An event, condition, signal or program-driven round has no
                // predictable deadline: its anchor is the firing instant.
                // A Grace round of a timed Trigger is not an event round and
                // keeps the old contract: a pre-roll window without a new
                // deadline gets no freshly encoded image on the host thread.
                let event_driven = !matches!(
                    config.source.kind,
                    crate::contract::config::SourceKind::Once
                        | crate::contract::config::SourceKind::Periodic
                );
                let preroll_window = matches!(
                    &feed.window,
                    crate::contract::config::FeedWindow {
                        preroll_ms: Some(_),
                        fps: Some(_),
                        ..
                    }
                );
                if preroll_window && !event_driven {
                    None
                } else if matches!(sample_at, SampleAt::Event | SampleAt::History) {
                    // `event`: the snapshot as of the event instant, multi-frame
                    // history windows included. `history`: the configured
                    // historical window, anchored at the event instant.
                    preroll.deliver_live(self, source, version.get(), feed, event_us, sample_now)
                } else {
                    preroll.deliver_live(self, source, version.get(), feed, now, now)
                }
            };
            let anchor = deadline.unwrap_or(now);
            let Some(block) = block else {
                // A test/bench staging block can still fill this feed in
                // RoundInputs; account for it as staged instead of claiming a
                // missing frame that the request actually carries.
                if let Some(staged) = self.staged_for_round(source, version.get()).get(assembly::capture_feed_key(feed.id))
                    && staged.generation == self.scene().generation
                    && let assembly::PreparedSample::Images(images) = &staged.sample
                    && !images.is_empty()
                    && assembly::staged_capture_valid(feed, images, now, self.scene().dpr())
                {
                    let newest = images.iter().map(|image| image.captured_us).max();
                    let oldest = images.iter().map(|image| image.captured_us).min();
                    reports.push(round::MediaFeedReport {
                        feed: feed.id,
                        window: feed_window_name(feed),
                        planned: images.len(),
                        filled: images.len(),
                        unique: images.len(),
                        complete: false,
                        duplicates: 0,
                        missing: 0,
                        truncated: false,
                        anchor_us: anchor,
                        now_us: now,
                        frame_ids: Vec::new(),
                        frame_times_us: Vec::new(),
                        frame_offsets_us: Vec::new(),
                        newest_age_us: newest.map(|at| now.saturating_sub(at)),
                        oldest_age_us: oldest.map(|at| now.saturating_sub(at)),
                        ready_hits: 0,
                        post_trigger_encodes: 0,
                        skipped_formats: Vec::new(),
                        staged: true,
                    });
                    continue;
                }
                let planned = planned_positions(feed);
                reports.push(round::MediaFeedReport {
                    feed: feed.id,
                    window: feed_window_name(feed),
                    planned,
                    filled: 0,
                    unique: 0,
                    complete: false,
                    duplicates: 0,
                    missing: planned,
                    truncated: false,
                    anchor_us: anchor,
                    now_us: now,
                    frame_ids: Vec::new(),
                    frame_times_us: Vec::new(),
                    frame_offsets_us: Vec::new(),
                    newest_age_us: None,
                    oldest_age_us: None,
                    ready_hits: 0,
                    post_trigger_encodes: 0,
                    skipped_formats: Vec::new(),
                    staged: false,
                });
                continue;
            };
            let captured = block
                .frames
                .last()
                .and_then(|wanted| {
                    preroll
                        .timeline()
                        .frames()
                        .find(|frame| frame.id == *wanted)
                })
                .map_or(block.prepared_us, |frame| frame.captured_us);
            // What the device reported about the block's first frame: the
            // ready key takes its geometry from there.
            let report = block
                .frames
                .first()
                .and_then(|wanted| preroll.frame_geometry(*wanted))
                .copied();
            let mut ready_hits = 0usize;
            let mut post_trigger_encodes = 0usize;
            let frame_offsets_us: Vec<i64> = block
                .frame_times_us
                .iter()
                .map(|at| *at as i64 - anchor as i64)
                .collect();
            // The provenance note travels directly behind each view image in
            // the next actual request: mode, encoding, window, source Trigger,
            // round, anchor and the captured frame times. It also states that
            // the observation is ephemeral.
            let view_note = view.as_ref().map(|view| {
                format!(
                    "view observation; ephemeral=true; mode={}; format={}; window={}; source={}; round={}; version={}; anchor_us={}; captured_us={}; frame_times_us={:?}; frame_offsets_us={:?}; planned={}; filled={}; complete={}; feed={}",
                    view.spec.mode.name(),
                    view.spec.format(),
                    view.spec.window_label(),
                    source_label,
                    id.get(),
                    view.version,
                    anchor,
                    captured,
                    block.frame_times_us,
                    frame_offsets_us,
                    block.planned,
                    block.filled,
                    block.complete,
                    crate::prompt::VIEW_FEED_ID,
                )
            });
            let images: Vec<assembly::PreparedImage> = block
                .images
                .iter()
                .enumerate()
                .filter_map(|(index, image)| {
                    // The encoder pool already made the JPEG and the Base64
                    // of a block that was ready in time: take the URL from the
                    // store and never encode on the host thread. The format of
                    // an image is the one it was actually encoded with: a
                    // skipped format leaves no hole in the order.
                    let format = block.image_formats.get(index)?;
                    // The ready key and the fallback host encode both use the
                    // quality the block was actually planned and encoded with:
                    // its declared capture feed quality (from the snapshot).
                    let ready = report.as_ref().and_then(|report| {
                        let key = preroll::key_of(&block, report, format, block.quality)?;
                        preroll.ready_get(&key, source)
                    });
                    let url = match ready {
                        Some(ready) => {
                            ready_hits += 1;
                            ready.payload().field().map(str::to_owned)
                        }
                        None => {
                            post_trigger_encodes += 1;
                            self.image_url_calls.fetch_add(1, Ordering::Relaxed);
                            image_url(image, block.quality)
                        }
                    };
                    url.map(|url| {
                        let mut annotations = image.annotations.clone();
                        if let Some(label) = &view_note {
                            annotations.push(crate::media::frame::Annotation {
                                kind: "view".to_owned(),
                                bbox: None,
                                clickable: false,
                                label: label.clone(),
                            });
                        }
                        assembly::PreparedImage {
                        url,
                        width: image.width,
                        height: image.height,
                        pinned: view_active,
                        captured_us: captured,
                        annotations,
                    }
                    })
                })
                .collect();
            let window = feed_window_name(feed);
            if images.is_empty() {
                // The pool produced no image this build can put in a request.
                self.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed.id,
                        "count": block.frames.len(),
                        "reason": "the prepared block could not be encoded for a request",
                    }),
                );
                reports.push(round::MediaFeedReport {
                    feed: feed.id,
                    window,
                    planned: block.planned,
                    filled: block.filled,
                    unique: block.frames.len(),
                    complete: false,
                    duplicates: block.duplicates,
                    missing: block.missing.len(),
                    truncated: block.truncated,
                    anchor_us: anchor,
                    now_us: now,
                    frame_ids: block.frames.clone(),
                    frame_times_us: block.frame_times_us.clone(),
                    frame_offsets_us,
                    newest_age_us: block.frame_times_us.last().map(|at| now.saturating_sub(*at)),
                    oldest_age_us: block.frame_times_us.first().map(|at| now.saturating_sub(*at)),
                    ready_hits,
                    post_trigger_encodes,
                    skipped_formats: block.skipped_formats.clone(),
                    staged: false,
                });
                continue;
            }
            if !block.missing.is_empty() || block.truncated {
                self.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed.id,
                        "count": block.missing.len(),
                        "truncated": block.truncated,
                        "reason": "the prepared block is short of the requested window",
                    }),
                );
            }
            reports.push(round::MediaFeedReport {
                feed: feed.id,
                window,
                planned: block.planned,
                filled: block.filled,
                unique: block.frames.len(),
                complete: block.complete,
                duplicates: block.duplicates,
                missing: block.missing.len(),
                truncated: block.truncated,
                anchor_us: anchor,
                now_us: now,
                frame_ids: block.frames.clone(),
                frame_times_us: block.frame_times_us.clone(),
                frame_offsets_us,
                newest_age_us: block.frame_times_us.last().map(|at| now.saturating_sub(*at)),
                oldest_age_us: block.frame_times_us.first().map(|at| now.saturating_sub(*at)),
                ready_hits,
                post_trigger_encodes,
                skipped_formats: block.skipped_formats.clone(),
                staged: false,
            });
            delivered.install(assembly::PreparedBlock {
                feed: assembly::capture_feed_key(feed.id),
                sample: assembly::PreparedSample::Images(images),
                prepared_us: block.prepared_us,
                generation: block.scene_generation,
            });
        }
        self.preroll = preroll;
        if let Some(state) = self.rounds.get_mut(id) {
            state.prepared = delivered;
            state.media = reports;
        }
    }

    /// Route one turn the scheduler emitted. Returns the round.
    ///
    /// `deadline` is the timer instant a scheduler pass emitted the turn for,
    /// when it was one; a round an event or a call started has none. A model
    /// round with a deadline receives the capture blocks pre-roll prepared
    /// for exactly that trigger, version, deadline and feed.
    /// Refresh macro symbols, then synchronize the recipe snapshot of the
    /// round that is about to assemble its model request. This runs at the
    /// start of a fresh round and on a deferred archive round's retry (both
    /// have not opened a model stream yet); it copies the live core-tool allow
    /// list as well as the symbol macro offers. A turn already in flight keeps
    /// its own recipe snapshot and never passes through here again.
    pub(super) fn refresh_round_symbols(&mut self, id: RoundId, now: u64) {
        macro_host::refresh_all(self, now);
        // Dynamic P04 schema: enabled host-published algorithms visible to the
        // caller Trigger (VIEW|HID|RUN) for this round. Computed before the
        // mutable split of self; in-flight rounds keep their own recipe copy.
        let source = self.rounds.get(id).and_then(|state| state.turn.as_ref()).map(|turn| turn.source());
        let algorithm_names = source.map(|source| Arc::new(self.tracking_visible_names_for(source)));
        let Self {
            rounds, harness, ..
        } = self;
        if let Some(turn) = rounds.get_mut(id).and_then(|state| state.turn.as_mut()) {
            harness.kernel().refresh_turn_symbol_macro_offers(turn);
            harness.kernel().refresh_turn_core_allowed(turn);
            harness.kernel().refresh_turn_track_algorithms(turn, algorithm_names);
        }
    }

    /// Map the kernel's additive tick-ledger observations to the event bus.
    fn drain_tick_events(&mut self) {
        for tick in self.harness.kernel_mut().take_tick_events() {
            let data = tick.to_json();
            self.bus.emit(
                tick.at_us,
                EventKind::Other("trigger.tick".to_owned()),
                Some(tick.trigger),
                None,
                data,
            );
        }
    }

    /// Map broadcast-event merge/drop receipts to trigger.event on the bus.
    fn drain_event_notices(&mut self) {
        for notice in self.harness.kernel_mut().take_event_notices() {
            let at = notice.at_us;
            let trigger = notice.trigger;
            let data = notice.to_json();
            self.bus.emit(
                at,
                EventKind::Other("trigger.event".to_owned()),
                Some(trigger),
                None,
                data,
            );
        }
    }

    pub(crate) fn dispatch_turn(&mut self, turn: Turn, deadline: Option<u64>, now: u64) -> RoundId {
        macro_host::refresh_all(self, now);
        let source = turn.source();
        let target = turn.target();
        let opportunity_us = turn.opportunity_us();
        let fired_tick = !turn.is_grace()
            && turn
                .config()
                .is_some_and(|config| config.source.kind == crate::contract::config::SourceKind::Periodic);
        // A tool Trigger is reachable only through a call. A signal carries no
        // reply channel — T03e gives a signal its payload and its sender, so
        // the sender alone no longer tells a signal from a call — and the round
        // is refused before it can occupy the tool's queue.
        if !turn.expects_reply() && self.tools.handles.values().any(|h| *h == source) {
            let id = self.begin_round(turn, now);
            self.fail_round(id, "a tool is reachable only through a call", now);
            return id;
        }
        let next_due = self.harness.kernel().next_due_us(source);
        self.bus.emit(
            now,
            EventKind::TriggerFired,
            Some(source),
            None,
            json!({"next_due_us": next_due}),
        );
        let id = self.begin_round(turn, now);
        if fired_tick {
            self.bus.emit(
                now,
                EventKind::Other("trigger.tick".to_owned()),
                Some(source),
                Some(id.get()),
                json!({
                    "opportunity_us": opportunity_us,
                    "due_us": opportunity_us,
                    "outcome": "fired",
                    "reason": null,
                    "merged_into": null,
                    "admission_wait_us": now.saturating_sub(opportunity_us),
                }),
            );
        }
        if let Some(voice) = self.pending_voice_payload.take()
            && let Some(state) = self.rounds.get_mut(id)
        {
            state.voice_payload = Some(voice);
        }
        if let Some(state) = self.rounds.get_mut(id) {
            state.deadline_us = deadline;
        }
        if matches!(target, Target::Llm) {
            #[cfg(feature = "sqlite")]
            self.ensure_archive_grants();
            self.deliver_prepared(id, now);
        }
        match target {
            Target::Llm => {
                self.model_rounds += 1;
                llm::start(self, id, now);
            }
            // A Kernel Program round goes through the same lane as any other
            // program: the kernel only accepts `invoke_kernel` on a turn the
            // lane has released.
            Target::Kernel(_) | Target::Program(_) | Target::Function(_) => {
                self.enqueue_program_round(id, now)
            }
            Target::Macro { id: macro_id, version } => {
                macro_host::start_direct(self, id, macro_id, version, now);
            }
        }
        id
    }

    /// Route a turn the kernel issued to a caller of this host and drive one
    /// step. Used by a host that produces turns outside the scheduler, for
    /// example the child of a `signals::call`.
    pub fn dispatch(&mut self, turn: Turn, now: u64) -> RoundId {
        self.now = now;
        #[cfg(feature = "sqlite")]
        self.sync_archive_acl();
        macro_host::refresh_all(self, now);
        let id = self.dispatch_turn(turn, None, now);
        self.drive(now);
        id
    }

    /// End a round whose turn the host no longer owns: the kernel already
    /// failed it (a dropped lane entry) or a runner holds it.
    pub fn abort_round_without_turn(&mut self, id: RoundId, reason: &str, now: u64) {
        let Some(existing) = self.rounds.get(id) else {
            return;
        };
        let mut data = json!({"reason": reason});
        existing.attach_audit_effect_ledger(&mut data);
        existing.attach_attribution(&mut data);
        let Some(round) = self.rounds.remove(id) else { return; };
        self.checkpoint_clear_dispatches_round(id, None);
        self.bus.emit(
            now,
            EventKind::RoundAborted,
            Some(round.source),
            Some(id.get()),
            data,
        );
    }

    fn enqueue_program_round(&mut self, id: RoundId, now: u64) {
        let Some(turn) = self.rounds.take_turn(id) else {
            return;
        };
        let source = turn.source();
        let target = turn.target();
        let program = target.program_id().unwrap_or_default();
        let function = self
            .harness
            .kernel()
            .entry_name(target)
            .unwrap_or("")
            .to_owned();
        self.next_event += 1;
        let event = self.next_event;
        match self
            .harness
            .kernel_mut()
            .enqueue_program(Invocation { turn, event })
        {
            Ok(superseded) => {
                if let Some(old) = superseded {
                    self.cancel_queued(program, old, now);
                }
                if let Some(round) = self.rounds.get_mut(id) {
                    round.phase = Phase::Preparing;
                }
                if self.rounds.get(id).is_some_and(|round| round.exclusive) {
                    self.exclusive_pending.push(id);
                }
                self.queued.push((program, id, event, function.clone()));
                self.bus.emit(
                    now,
                    EventKind::ProgramEnqueued,
                    Some(source),
                    Some(id.get()),
                    json!({"program": program, "function": function}),
                );
            }
            Err(invocation) => {
                // The lane is full: the host retries after a backoff or fails
                // explicitly.
                let at = self.retry_at(now, 0);
                self.retry.push((invocation, id, 0, at));
                self.bus.emit(
                    now,
                    EventKind::ProgramEnqueued,
                    Some(source),
                    Some(id.get()),
                    json!({"program": program, "function": function, "queued": false, "reason": "the lane is full"}),
                );
            }
        }
    }

    /// The round a runner dequeued, by the event reference of its invocation.
    pub(crate) fn take_queued(&mut self, program: u64, event: u64) -> Option<RoundId> {
        let index = self
            .queued
            .iter()
            .position(|(p, _, e, _)| *p == program && *e == event)?;
        Some(self.queued.remove(index).1)
    }

    /// A full program lane returned this invocation for a later retry.
    /// Runners must leave both the turn and its round with the host.
    pub fn awaiting_lane_retry(&self, round: RoundId) -> bool {
        self.retry.iter().any(|(_, id, _, _)| *id == round)
    }

    /// The host-owned event reference of a round whose invocation is still in
    /// the host queue. A runner that adopts the round before the kernel lane
    /// releases it uses this to match the released invocation to its round
    /// exactly, instead of assuming the round order equals the dequeue order.
    pub fn queued_event(&self, round: RoundId) -> Option<u64> {
        self.queued
            .iter()
            .find(|(_, id, _, _)| *id == round)
            .map(|(_, _, event, _)| *event)
    }

    /// Forget the queue entry of a round another runner adopted. That runner
    /// owns the round from then on: the host no longer counts it as queued,
    /// and an emergency stop does not announce a cancellation for it.
    pub fn forget_queued_round(&mut self, round: RoundId) -> bool {
        let before = self.queued.len();
        self.queued.retain(|(_, id, _, _)| *id != round);
        self.queued.len() != before
    }

    /// Forget the exclusive-pending entry of a round another runner adopted.
    /// The runner binds the exclusive instance itself.
    pub fn forget_exclusive_pending(&mut self, round: RoundId) -> bool {
        let before = self.exclusive_pending.len();
        self.exclusive_pending.retain(|id| *id != round);
        self.exclusive_pending.len() != before
    }

    /// A queued invocation the kernel dropped: its round ends without a turn
    /// of its own, because the kernel already failed it.
    pub(crate) fn cancel_queued(&mut self, program: u64, event: u64, now: u64) {
        let Some(index) = self
            .queued
            .iter()
            .position(|(p, _, e, _)| *p == program && *e == event)
        else {
            return;
        };
        let (_, round, _, function) = self.queued.remove(index);
        let latest = self.rounds.get(round).and_then(|r| r.config.as_ref())
            .is_some_and(|c| c.target.policy == crate::contract::config::Policy::Latest);
        self.bus.emit(
            now,
            EventKind::ProgramCancelled,
            None,
            Some(round.get()),
            json!({"program": program, "function": function, "event": event, "reason": "dropped from the lane"}),
        );
        self.forget_exclusive_pending(round);
        if latest {
            self.abort_round_without_turn(round, "dropped from the lane", now);
        } else {
            self.rounds.remove(round);
        }
    }

    /// The instant of the next attempt of a handed-back invocation. The
    /// interval is `programs.retry_us` and doubles with every attempt.
    fn retry_at(&self, now: u64, attempts: u32) -> u64 {
        let base = self.config.programs.retry_us.max(1);
        let factor = 1u64 << attempts.min(16);
        now.saturating_add(base.saturating_mul(factor))
    }

    /// Retry the invocations a full lane refused once their interval has
    /// elapsed, or fail them explicitly.
    fn retry_lanes(&mut self, now: u64) {
        if self.retry.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.retry);
        let mut again = Vec::new();
        for (invocation, round, attempts, at) in pending {
            if at > now {
                again.push((invocation, round, attempts, at));
                continue;
            }
            let target = invocation.turn.target();
            let program = target.program_id().unwrap_or_default();
            let function = self
                .harness
                .kernel()
                .entry_name(target)
                .unwrap_or("")
                .to_owned();
            let source = invocation.turn.source();
            let event = invocation.event;
            match self.harness.kernel_mut().enqueue_program(invocation) {
                Ok(superseded) => {
                    if let Some(old) = superseded {
                        self.cancel_queued(program, old, now);
                    }
                    self.queued.push((program, round, event, function.clone()));
                    self.bus.emit(
                        now,
                        EventKind::ProgramEnqueued,
                        Some(source),
                        Some(round.get()),
                        json!({"program": program, "function": function, "retried": attempts + 1}),
                    );
                }
                Err(invocation) if attempts + 1 < 8 => {
                    let next = self.retry_at(now, attempts + 1);
                    again.push((invocation, round, attempts + 1, next));
                }
                Err(invocation) => {
                    let turn = invocation.turn;
                    if let Some(state) = self.rounds.get_mut(round) {
                        state.turn = Some(turn);
                    }
                    self.fail_round(round, "the program lane stayed full", now);
                }
            }
        }
        self.retry = again;
    }

    /// A program with no runner never dispatches: its queued invocations are
    /// failed and their rounds aborted.
    fn drain_unrouted_programs(&mut self, now: u64) {
        let routed: Vec<u64> = self
            .runners
            .iter()
            .flat_map(|runner| runner.programs())
            .collect();
        let mut keep = Vec::new();
        let mut unrouted = Vec::new();
        for entry in std::mem::take(&mut self.queued) {
            if routed.contains(&entry.0) {
                keep.push(entry);
            } else {
                unrouted.push(entry);
            }
        }
        self.queued = keep;
        for (program, round, event, function) in unrouted {
            let _ = self.harness.kernel_mut().drain_program(program, |_event| {});
            self.bus.emit(
                now,
                EventKind::ProgramCancelled,
                None,
                Some(round.get()),
                json!({"program": program, "function": function, "event": event, "reason": "no runner is installed"}),
            );
            self.rounds.remove(round);
        }
    }

    /// Turn the kernel's configuration events into observation events.
    fn drain_config_events(&mut self) {
        let kernel_id = self.harness.kernel().id;
        for event in self.harness.kernel_mut().drain_events() {
            let label = event
                .after
                .as_ref()
                .or(event.before.as_ref())
                .map(|c| c.identity.id.clone())
                .unwrap_or_default();
            let handle = handle_of_label(kernel_id, &label);
            let actor = match &event.by {
                crate::contract::Actor::Host => "host".to_owned(),
                crate::contract::Actor::System => "system".to_owned(),
                crate::contract::Actor::Trigger(id) => id.clone(),
            };
            let changes: Vec<serde_json::Value> = event
                .changes
                .iter()
                .map(|change| {
                    json!({
                        "path": change.path.to_string(),
                        "before": change.before,
                        "after": change.after,
                    })
                })
                .collect();
            match event.kind {
                ConfigEventKind::Created => {
                    let source = event
                        .after
                        .as_ref()
                        .map(|c| c.source.kind.as_str().to_owned())
                        .unwrap_or_default();
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerCreated,
                        handle,
                        None,
                        json!({
                            "config_version": event.version.get(),
                            "source": source,
                            "group": event.after.as_ref().and_then(|c| c.identity.group.as_deref()),
                            "labels": event.after.as_ref().map(|c| &c.identity.labels),
                            "status": "running",
                        }),
                    );
                    // A Trigger created through `tg new`/`copy` carries its own
                    // effective configuration: bind its voice lane or raise.
                    // Use the Created snapshot itself: an edit queued behind it
                    // is applied by its own Edited event, not by this creation.
                    if let Some(handle) = handle
                        && let Some(config) = event
                            .after
                            .clone()
                            .or_else(|| self.harness.kernel().config(handle).cloned())
                    {
                        // Reincarnation publishes the new generation's Created
                        // event before the old generation's Deleted event. The
                        // old handle still recorded as voice/raise owner is
                        // the replaced generation of this same slot (it is no
                        // longer a live config in the kernel), so move its
                        // binding to the new generation before applying the
                        // new configuration. A live owner in another slot is
                        // never touched and still refuses the new binding.
                        let (stale_voice, stale_boost) = {
                            let kernel = self.harness.kernel();
                            let stale = |owner: Handle| {
                                owner != handle
                                    && owner.slot == handle.slot
                                    && kernel.config(owner).is_none()
                            };
                            (
                                kernel.voice_binding().filter(|owner| stale(*owner)),
                                kernel
                                    .active_burst()
                                    .map(|(owner, _, _)| owner)
                                    .filter(|owner| stale(*owner)),
                            )
                        };
                        if let Some(owner) = stale_voice {
                            self.harness.kernel_mut().unbind_voice(owner);
                        }
                        if let Some(owner) = stale_boost {
                            self.harness.kernel_mut().withdraw_burst(owner);
                        }
                        // A Created event for a handle this host did not already
                        // bind (tg new/copy/reincarnation) establishes its raise
                        // at the creation instant. `Host::register` already bound
                        // the same handle and recorded its budget; its later
                        // Created drain only reconciles against that record and
                        // must not move the deadline to the step clock.
                        if self.budget_applied.contains_key(&handle) {
                            let now = self.now.max(event.at_us);
                            self.sync_effective_budget(handle, &config, event.at_us, now);
                        } else {
                            let now = self.now.max(event.at_us);
                            self.apply_budget(handle, &config, event.at_us, now);
                        }
                    }
                }
                ConfigEventKind::Edited | ConfigEventKind::Retargeted => {
                    // Blocks prepared for another version of this Trigger are
                    // dropped: geometry and formats live in the version.
                    if let Some(handle) = handle {
                        self.preroll.ready_invalidate(
                            crate::media::ready::Invalidation::Version {
                                trigger: handle,
                                version: event.version.get(),
                            },
                        );
                    }
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerConfigChanged,
                        handle,
                        None,
                        json!({"version": event.version.get(), "actor": actor, "changes": changes}),
                    );
                    // The replacement is effective now (immediately, or once
                    // the in-flight rounds drained). Read the kernel's effective
                    // configuration here, never the event's parked target: a
                    // managed `tg set` queues its Edited event before a Drain
                    // replacement is installed. The tracked last-applied budget
                    // decides whether voice (always refreshed) or the raise
                    // (only on a real burst/TTL change) is reconciled.
                    if let Some(handle) = handle
                        && let Some(config) = self.harness.kernel().config(handle).cloned()
                    {
                        // `event.at_us` is the effective instant (when the
                        // replacement became the kernel configuration), which
                        // is the grant/TTL anchor. `self.now` is only the later
                        // host step that processes the observation: a deadline
                        // already elapsed by then must not be left live.
                        let now = self.now.max(event.at_us);
                        self.sync_effective_budget(handle, &config, event.at_us, now);
                    }
                }
                kind => {
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerStateChanged,
                        handle,
                        None,
                        json!({"from": "", "to": kind.as_str(), "note": event.note}),
                    );
                    if matches!(
                        kind,
                        ConfigEventKind::Stopped
                            | ConfigEventKind::Deleted
                            | ConfigEventKind::Expired
                            | ConfigEventKind::Exhausted
                            | ConfigEventKind::Revoked
                    ) {
                        if let Some(handle) = handle {
                            self.preroll.ready_invalidate(
                                crate::media::ready::Invalidation::Revoked { reader: handle },
                            );
                            // A finished instance keeps no voice lane and no
                            // temporary raise: both belong to the live generation.
                            self.harness.kernel_mut().unbind_voice(handle);
                            self.harness.kernel_mut().withdraw_burst(handle);
                            self.budget_applied.remove(&handle);
                        }
                        self.bus.emit(
                            event.at_us,
                            EventKind::TriggerFinished,
                            handle,
                            None,
                            json!({"status": kind.as_str(), "reason": actor}),
                        );
                        // A stopped/revoked producer's cached Program text is
                        // cleared; a later block sees an explicit stopped state,
                        // never the old bytes.
                        if let Some(handle) = handle {
                            for output in self.program_output.values_mut() {
                                if output.producer == handle {
                                    output.text.clear();
                                    output.truncated = false;
                                    output.state = ProgramTextState::Failed("producer stopped".to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The sampling time declared for a capture feed: the first enabled
/// image/video input block whose `source` names `feed:<id>`. The id is parsed
/// as a number exactly as `contract::validate::parse_source` does, so an
/// equivalent spelling such as `feed:01` selects the same feed and cannot
/// silently fall back to `latest`. Without such a block (or when it is
/// disabled) the feed is sampled `latest`, the historical default of the
/// field. `contract::validate` refuses two enabled blocks on the same numeric
/// feed with different `sample_at` values, so this is unambiguous.
fn feed_sample_at(config: &crate::contract::TriggerConfig, feed_id: u32) -> crate::contract::config::SampleAt {
    use crate::contract::config::{BlockKind, SampleAt};
    config
        .input
        .blocks
        .iter()
        .find(|block| {
            block.enabled
                && matches!(block.kind, BlockKind::Image | BlockKind::Video)
                && block
                    .source
                    .as_deref()
                    .and_then(|source| source.strip_prefix("feed:"))
                    .and_then(|id| id.parse::<u32>().ok())
                    == Some(feed_id)
        })
        .map_or(SampleAt::Latest, |block| block.sample_at)
}

/// The window name of a feed, as the media report and the evidence use it.
fn feed_window_name(feed: &crate::contract::config::FeedSpec) -> String {
    let window = &feed.window;
    if window.latest.is_some() {
        "latest"
    } else if window.at_ms.is_some() {
        "at_ms"
    } else if window.range_ms.is_some() {
        "range_ms"
    } else if window.preroll_ms.is_some() {
        "preroll_ms"
    } else {
        "invalid"
    }
    .to_owned()
}

/// Positions a feed's window asks for, used for a round that got no block at
/// all: the denominator is the configured window, not zero.
fn planned_positions(feed: &crate::contract::config::FeedSpec) -> usize {
    let window = &feed.window;
    if let Some(latest) = &window.latest {
        return latest.count as usize;
    }
    if window.at_ms.is_some() {
        return 1;
    }
    let span_us = if let Some(range) = window.range_ms {
        i128::from(range[1] - range[0]) * 1000
    } else if let Some(preroll) = window.preroll_ms {
        i128::from(preroll.wrapping_mul(1000))
    } else {
        return 0;
    };
    let Some(fps) = window.fps else {
        return 0;
    };
    if !fps.is_finite() || fps <= 0.0 || span_us < 0 {
        return 0;
    }
    let step = (1_000_000.0 / fps).round().max(1.0) as i128;
    (span_us / step + 1) as usize
}

/// The URL one encoded image carries in a request. The pixels are encoded as
/// JPEG here; a build without the codec cannot send the image and says so
/// instead of inventing one.
fn image_url(image: &crate::media::frame::EncodedImage, quality: u8) -> Option<String> {
    let jpeg = crate::media::codec::encode_jpeg(&image.pixels, image.width, image.height, quality).ok()?;
    Some(format!(
        "data:image/jpeg;base64,{}",
        crate::adapter::base64_encode(&jpeg)
    ))
}

/// `T<n>` or `T<n>.<g>` as the kernel handle it names.
fn handle_of_label(kernel: u64, label: &str) -> Option<Handle> {
    let rest = label.strip_prefix('T')?;
    let (slot, generation) = rest.split_once('.').unwrap_or((rest, "1"));
    Some(Handle {
        kernel,
        slot: slot.parse::<usize>().ok()?.checked_sub(1)?,
        generation: generation.parse().ok()?,
    })
}

/// Whether the scheduler refuses to start a round of this slot right now.
fn halted(slot: &crate::Slot) -> bool {
    slot.paused
        || slot.awaiting.is_some()
        || slot.pending.is_some()
        || slot.config.as_ref().is_some_and(|c| !c.lifecycle.enabled)
}

/// The instance has no round left to start.
fn exhausted(slot: &crate::Slot) -> bool {
    slot.runtime.spent
        || slot
            .config
            .as_ref()
            .is_some_and(|c| c.limits.max_fires.is_some_and(|n| slot.fires >= u64::from(n)))
}

/// `lifecycle.renew_mode = once`: the instance ends after the round it started.
fn single_round(slot: &crate::Slot) -> bool {
    slot.fires >= 1
        && slot
            .config
            .as_ref()
            .is_some_and(|c| c.lifecycle.renew_mode == crate::contract::config::RenewMode::Once)
}

/// The instant at which a round's freshness budget runs out. After it the
/// next step is productive: the effect is settled as stale.
fn round_deadline(round: &RoundState) -> Option<u64> {
    round.action_deadline_us()
}

/// The configuration of a signal-sourced tool Trigger.
fn tool_trigger_config(program: u64, function: &str, signal: &str) -> TriggerConfig {
    use crate::contract::config::{
        Policy as QueuePolicy, ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind,
    };
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: signal.to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: program,
        version: None,
        function: function.to_owned(),
    });
    // The any/track entries allow two concurrent calls and every reservation
    // is arbitrated atomically by the shared ledger. Serializing the tool lane
    // (or admitting only one in-flight call) would hide that arbitration: a
    // second trigger could not even reach the ledger while the first waited
    // for its device receipt. Parallel lets the ledger, not the queue, decide.
    config.target.policy = QueuePolicy::Parallel;
    config.schedule.max_inflight = Some(2);
    config.lifecycle.renew_mode = RenewMode::Auto;
    // A tool Trigger serves for the life of the host.
    config.limits.expires_at_us = Some(u64::MAX);
    config
}


#[cfg(test)]
mod pump_order_stress {
    use super::*;
    use crate::adapter::{
        Caps, Device, DeviceMessage, DeviceRequest, Event, EventKind as AdapterEventKind,
        Response, ResponseBody, Ticket,
    };
    use std::sync::atomic::AtomicU64;

    /// Each device poll produces a batch in a global poll order: event, two
    /// ticket responses, then Closed. The batch's first stamp is 4*poll+1.
    #[derive(Default)]
    struct OrderingDevice {
        next_poll: AtomicU64,
        polls: AtomicU64,
    }

    impl Device for OrderingDevice {
        fn send(&self, _request: DeviceRequest, _now_us: u64) -> Ticket { Ticket::new(0) }
        fn poll(&self) -> Vec<DeviceMessage> {
            let seq = self.next_poll.fetch_add(1, Ordering::SeqCst);
            self.polls.fetch_add(1, Ordering::SeqCst);
            let base = seq * 4 + 1;
            vec![
                DeviceMessage::Event(Event {
                    kind: AdapterEventKind::Other("order".to_owned()),
                    epoch: None,
                    revision: None,
                    data: serde_json::json!({ "seq": base }),
                }),
                DeviceMessage::Response(Response {
                    ticket: Ticket::new(base + 1),
                    sent_us: seq,
                    body: ResponseBody::Release(Vec::new()),
                }),
                DeviceMessage::Response(Response {
                    ticket: Ticket::new(base + 2),
                    sent_us: seq,
                    body: ResponseBody::Release(Vec::new()),
                }),
                DeviceMessage::Closed { reason: format!("batch-{}", base + 3) },
            ]
        }
        fn cancel(&self, _tickets: &[Ticket]) {}
        fn estop(&self, _reason: &str) {}
        fn caps(&self) -> Caps { Caps::default() }
    }

    fn stamp(message: &DeviceMessage) -> u64 {
        match message {
            DeviceMessage::Event(event) => event.data["seq"].as_u64().expect("event seq"),
            DeviceMessage::Response(response) => response.ticket.get(),
            DeviceMessage::Closed { reason } => reason.strip_prefix("batch-").expect("closed stamp").parse().expect("numeric closed stamp"),
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn pump_thread_and_poll_now_never_overtake_each_others_event_response_closed_batches() {
        let device = Arc::new(OrderingDevice::default());
        let mut pump = DevicePump::start(
            device.clone(),
            StopHandle::new(),
            Duration::from_micros(1),
            Duration::from_millis(1),
        )
        .expect("pump thread");
        pump.set_active(true);
        let _ = pump.poll_now(77); // establishes the repeated instant for direct drains
        let mut collected: Vec<DeviceMessage> = Vec::new();
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let _ = pump.poll_now(77);
            collected.extend(pump.take());
            std::thread::yield_now();
        }
        pump.set_active(false);
        std::thread::sleep(Duration::from_millis(5));
        collected.extend(pump.take());
        pump.shutdown();
        collected.extend(pump.take());
        let polls = device.polls.load(Ordering::SeqCst);
        assert!(polls >= 20, "both the pump thread and direct host polls participated: {polls}");
        assert_eq!(collected.len() as u64, polls * 4, "every polled message was drained exactly once");
        let stamps: Vec<u64> = collected.iter().map(stamp).collect();
        assert_eq!(stamps.first().copied(), Some(1));
        assert_eq!(stamps.last().copied(), Some(polls * 4));
        assert!(stamps.windows(2).all(|pair| pair[1] == pair[0] + 1), "event -> response -> response -> Closed batches are globally poll-ordered without overtaking: {stamps:?}");
        for batch in stamps.chunks_exact(4) {
            assert_eq!(batch[0] % 4, 1, "batch starts on its poll stamp");
            assert_eq!(batch[3], batch[2] + 1, "Closed stays last in its batch");
        }
    }
}
