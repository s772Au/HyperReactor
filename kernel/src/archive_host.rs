//! Archive host: context query and edit for model rounds.
//!
//! This module is an independent bridge between the immutable checkpoint
//! archive (`history::Archive`), its asynchronous writer (`history::Writer`),
//! SQL text production (`sql_source::SqlSource`) and a host that runs model
//! rounds. It owns no kernel or host state:
//!
//! * `ArchiveHost::query` produces bounded SQL text for one `sql` input block
//!   of one round, as the round's principal, without blocking the caller
//!   unless the caller hands it a non-zero wait budget.
//! * `ArchiveHost::query_sql` runs a model-issued read-only SQL query under the
//!   same identity and ACL.
//! * `ArchiveHost::edit` applies a `Keep` / `Delete` / `Edit` intent to the
//!   round's current checkpoint and publishes a new immutable node, returning
//!   the complete prefix the next round should run from.
//! * `ArchiveHost::commit` hands a committed branch point to the asynchronous
//!   writer; `ArchiveHost::await_writes` is the bounded read-your-writes
//!   barrier and `ArchiveHost::caught_up` is its non-blocking probe.
//!
//! Authorization is `history`'s ACL: a non-host principal is derived from its
//! Trigger handle (`harness::id`), Ring and clearance. The trusted host root
//! (`Principal::host()`) is unrestricted. A refused operation writes nothing.
//!
//! See `docs/ARCHIVE-HOST.md` for the API table, error taxonomy and the host
//! wiring guide.
#![cfg(feature = "sqlite")]

use crate::{
    Handle, Ring, Turn,
    history::{self, Archive, ContentClass, Principal, Verb, Writer},
    host::intent::EditOp as HostEditOp,
    prompt::CachePoint,
    sql_source::{Program, Reject, SqlBlock, SqlSource, SqlText, TextLimits},
};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    fmt::{self, Write as _},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

// Test-only, one-shot handoff fault. Compiled only into the library's own
// `#[cfg(test)]` target; normal/release builds contain no injection path and
// no environment variable or public API is added. Tests can make the real
// ArchiveHost::commit handoff refuse once while commit_ready preflight stays
// untouched, exercising the host's post-preflight atomicity path.
#[cfg(test)]
thread_local! {
    static FAIL_NEXT_ARCHIVE_HANDOFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
pub(crate) fn fail_next_archive_handoff_once() {
    FAIL_NEXT_ARCHIVE_HANDOFF.with(|flag| flag.set(true));
}
#[cfg(test)]
fn take_archive_handoff_failure() -> bool {
    FAIL_NEXT_ARCHIVE_HANDOFF.with(|flag| flag.replace(false))
}

/// Capacity of the asynchronous writer queue owned by one host.
pub const WRITE_QUEUE: usize = 256;
/// Most times a host restarts a failed writer for its uncommitted points.

/// Why an archive operation was refused or failed. Every variant is a
/// different outcome; none of them is reported as a successful empty result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No archive is wired into this host.
    NoArchive,
    /// The caller's principal lacks the ACL grant this operation needs.
    NotAuthorized,
    /// The archive holds no node with this id.
    UnknownNode(i64),
    /// A SQL Program, its `sql:<name>` source or its text Feed is not wired.
    NotWired(String),
    /// The archive or the SQL surface failed while reading or writing.
    QueryFailed(String),
    /// The request is well formed but refused: protected items, an unpaired
    /// tool call, an out-of-range edit cursor, an empty intent, or a current
    /// checkpoint that is not visible yet.
    Rejected(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoArchive => f.write_str("no archive is wired into this host"),
            Self::NotAuthorized => f.write_str("not authorized"),
            Self::UnknownNode(id) => write!(f, "unknown archive node {id}"),
            Self::NotWired(reason) => write!(f, "not wired: {reason}"),
            Self::QueryFailed(message) => write!(f, "query failed: {message}"),
            Self::Rejected(reason) => write!(f, "rejected: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Translate a storage or ACL error from `history` into this module's
/// taxonomy. Denied stays distinct from every other failure.
fn history_error(error: history::Error) -> Error {
    match error {
        history::Error::Denied => Error::NotAuthorized,
        history::Error::Protected => {
            Error::Rejected("protected items (system / developer) cannot be deleted or replaced".into())
        }
        history::Error::Unpaired => {
            Error::Rejected("tool calls and their results must be kept, deleted or replaced together".into())
        }
        history::Error::Invalid => {
            Error::Rejected("the edit operations do not fit the source items".into())
        }
        history::Error::Limit => Error::Rejected("archive limit exceeded".into()),
        history::Error::Unavailable => Error::QueryFailed("archive unavailable".into()),
        // `QueryFailed` carries the bare reason; `Display` adds the single
        // "query failed: " prefix.
        history::Error::Sql(e) => Error::QueryFailed(e.to_string()),
        history::Error::Json(e) => Error::QueryFailed(format!("archive encoding failed: {e}")),
        history::Error::Io(e) => Error::QueryFailed(format!("revocation journal: {e}")),
    }
}

impl Error {
    /// Classify a [`SqlText`] produced by [`ArchiveHost::query`] into the
    /// error taxonomy. `Rows`, `Empty` and the retryable
    /// `Failed("not yet visible")` have no terminal error (`None`);
    /// `NotWired(reason)` becomes `NotWired`; `Failed("not authorized")`
    /// becomes `NotAuthorized`; a failed query becomes `QueryFailed` with the
    /// bare reason (the `query failed: ` prefix is added once by `Display`);
    /// budget and invalid-query failures become `Rejected`.
    pub fn from_sql_text(text: &SqlText) -> Option<Self> {
        match text {
            SqlText::Rows { .. } | SqlText::Empty => None,
            SqlText::NotWired(reason) => Some(Self::NotWired(reason.clone())),
            SqlText::Failed(message) if message == "not authorized" => {
                Some(Self::NotAuthorized)
            }
            SqlText::Failed(message) if message == "not yet visible" => None,
            SqlText::Failed(message) => {
                if let Some(reason) = message.strip_prefix("query failed: ") {
                    Some(Self::QueryFailed(reason.to_owned()))
                } else if message == "query budget exceeded" || message == "invalid query" {
                    Some(Self::Rejected(message.clone()))
                } else {
                    Some(Self::QueryFailed(message.clone()))
                }
            }
        }
    }
}

/// One context edit operation, as the host parser seals it: counts are
/// positive original units of the source node and share one zero-based
/// cursor; the tail after the last operation is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOp {
    /// Keep `n` units unchanged (an unspecified tail is retained).
    Keep(u64),
    /// Delete `n` units.
    Delete(u64),
    /// Replace `n` units with one user message carrying this text.
    Edit(u64, String),
}

impl EditOp {
    fn to_history(&self) -> Result<history::Op, Error> {
        let count = |n: u64| {
            usize::try_from(n)
                .map_err(|_| Error::Rejected("edit count does not fit this platform".into()))
        };
        Ok(match self {
            Self::Keep(n) => history::Op::Keep(count(*n)?),
            Self::Delete(n) => history::Op::Delete(count(*n)?),
            Self::Edit(n, text) => history::Op::Edit(count(*n)?, text.clone()),
        })
    }
}

impl From<&HostEditOp> for EditOp {
    fn from(op: &HostEditOp) -> Self {
        match op {
            HostEditOp::Keep(n) => Self::Keep(*n),
            HostEditOp::Delete(n) => Self::Delete(*n),
            HostEditOp::Edit(n, text) => Self::Edit(*n, text.clone()),
        }
    }
}

impl From<HostEditOp> for EditOp {
    fn from(op: HostEditOp) -> Self {
        Self::from(&op)
    }
}

/// The round on whose behalf an archive operation runs.
///
/// `trigger: None` is the trusted host root (`Principal::host()`, not subject
/// to grants). `trigger: Some(handle)` derives the principal from the handle
/// (`harness::id`), its Ring and its configured clearance.
///
/// `node` is the checkpoint the round's context is anchored at. `None` asks
/// the host for the checkpoint currently mapped to `trigger` (see
/// [`ArchiveHost::head`]). `into` optionally files a cross-branch edit into
/// the branch of that node; it needs a `write` grant on that branch for a
/// non-host caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundRef {
    pub trigger: Option<Handle>,
    pub ring: Ring,
    pub node: Option<i64>,
    pub into: Option<i64>,
}

impl RoundRef {
    /// An unrestricted host-root operation on an explicit node.
    pub fn host(node: i64) -> Self {
        Self {
            trigger: None,
            ring: Ring::System,
            node: Some(node),
            into: None,
        }
    }

    /// A Trigger round on an explicit node.
    pub fn trigger(handle: Handle, ring: Ring, node: i64) -> Self {
        Self {
            trigger: Some(handle),
            ring,
            node: Some(node),
            into: None,
        }
    }

    /// A Trigger round on whatever checkpoint is mapped to `handle`.
    pub fn mapped(handle: Handle, ring: Ring) -> Self {
        Self {
            trigger: Some(handle),
            ring,
            node: None,
            into: None,
        }
    }

    /// File the result into the branch of `target` instead of the source
    /// branch.
    pub fn into_branch(mut self, target: i64) -> Self {
        self.into = Some(target);
        self
    }

    /// The trusted host root on the mapped host checkpoint.
    pub fn host_mapped() -> Self {
        Self {
            trigger: None,
            ring: Ring::System,
            node: None,
            into: None,
        }
    }
}

/// What a successful [`ArchiveHost::edit`] produced.
///
/// `node` is the new immutable edit node, `branch` the branch root it is
/// filed into (the `edited_into` of the new node), `previous_branch` the
/// branch root the source belonged to. `prefix` is the complete prefix the
/// next round should run from (`load(node)`); it carries the archive stamp of
/// `node`, so later commits saved from it attach under this node.
#[derive(Debug, Clone)]
pub struct EditOutcome {
    /// Id of the newly published edit node.
    pub node: i64,
    /// Branch root the new node belongs to.
    pub branch: i64,
    /// Branch root the source node belonged to before the edit.
    pub previous_branch: i64,
    /// Source node the edit was derived from.
    pub source: i64,
    /// Actor id recorded on the node and the edit index (`host` for the root).
    pub actor: String,
    /// Complete self-contained prefix for the next round.
    pub prefix: Arc<CachePoint>,
    /// Number of items in `prefix` (the length of the next-round prefix).
    pub prefix_items: usize,
    /// Number of items in the source node.
    pub source_items: usize,
}

impl EditOutcome {
    /// Whether the edit moved the result into a different branch.
    pub fn rebranched(&self) -> bool {
        self.branch != self.previous_branch
    }
}

/// One observable archive fact. Only successful edits emit an event; a
/// refused edit changes neither the archive nor the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveEvent {
    Edited {
        trigger: Option<Handle>,
        node: i64,
        branch: i64,
        source: i64,
        actor: String,
        prefix_items: usize,
    },
}

/// Capacity of the archive event log kept for a caller that does not drain it.
/// Edit events are small, but a long-running Trigger may edit its history every
/// round; an undrained log must not grow without bound. Older events are
/// evicted from the front and counted in [`ArchiveHost::dropped_events`] so a
/// loss is observable rather than silent.
pub const EVENT_LOG_CAPACITY: usize = 256;

/// Bounded archive event log. `dropped` is cumulative and survives a drain
/// (draining only empties `entries`).
#[derive(Default)]
struct EventLog {
    entries: VecDeque<ArchiveEvent>,
    dropped: u64,
}

impl EventLog {
    fn push(&mut self, event: ArchiveEvent) {
        while self.entries.len() >= EVENT_LOG_CAPACITY {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(event);
    }
    fn take(&mut self) -> Vec<ArchiveEvent> {
        self.entries.drain(..).collect()
    }
}

/// One SQL read this host answered (or refused), with the write watermark it
/// was required to observe and the version that was actually visible when the
/// result was decided. Recorded for `ArchiveHost::query` (a configured
/// `sql:` context block) and `ArchiveHost::sql_query` (the model's `sql`
/// tool).
///
/// * `required` — v: the writer's `queued` ticket count when the query
///   started (every point enqueued through this host's writer up to then).
/// * `visible_tickets` — the writer's `done` ticket count when the result
///   was decided; `visible_version` is the highest node id of those commits.
/// * `pending` / `covered` — the `SqlSource` bookkeeping: commits enqueued
///   through it and commits a completed barrier recorded as visible.
///   A deferred context read reports its own prefix, excluding later writes.
///
/// A record whose `state` is `Rows` or `Empty` always satisfies
/// `visible_tickets >= required` and `covered >= pending`. A result decided
/// before that watermark is `NotYetVisible` (never a successful answer with
/// older value); waiting with a budget either reaches the watermark or ends as
/// that explicit failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryWatermark {
    /// `"context"` for a `sql:` input block, `"tool"` for `sql_query`.
    pub kind: &'static str,
    /// `Rows`, `Empty`, `NotYetVisible`, `NotAuthorized`, `NotWired`,
    /// `QueryFailed`, `Rejected`, or `NoArchive`.
    pub state: String,
    pub required: u64,
    pub visible_tickets: u64,
    pub covered: u64,
    pub pending: u64,
    pub visible_version: i64,
    /// How long a budgeted `query` waited for visibility, microseconds.
    pub waited_us: u64,
}

/// Visibility requirement of an already started input query. Ticket numbers
/// are local to one writer, even when a restart reopens the same database.
#[derive(Debug)]
pub(crate) struct ContextRead {
    writer: std::sync::Weak<Writer>,
    required: u64,
    pending: u64,
}

impl QueryWatermark {
    /// Whether the record reports a successful read: only then must the
    /// required watermark have been visible.
    pub fn succeeded(&self) -> bool {
        matches!(self.state.as_str(), "Rows" | "Empty")
    }
    /// Whether the required watermark v was visible when the answer was
    /// decided (`done >= required` and `covered >= pending`).
    pub fn reached(&self) -> bool {
        self.visible_tickets >= self.required && self.covered >= self.pending
    }
}

const QUERY_WATERMARKS: usize = 256;

/// Identity table shared with the `SqlSource` closure. A Trigger is resolved
/// from its handle: the kernel handle is its identity, its Ring is an audit
/// label and its clearance defaults to zero. The host may override either.
#[derive(Default)]
struct Identities {
    principals: Mutex<HashMap<Handle, Principal>>,
    clearances: Mutex<HashMap<Handle, u8>>,
    classes: Mutex<HashMap<Handle, ContentClass>>,
}

impl Identities {
    fn resolve(&self, handle: Handle, ring: Ring) -> Option<Principal> {
        if let Some(principal) = self
            .principals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
        {
            return Some(principal.clone());
        }
        let clearance = self
            .clearances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
            .copied()
            .unwrap_or(0);
        let allowed_classes = self
            .classes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle)
            .copied()
            .unwrap_or_default();
        Principal::new(crate::harness::id(handle), ring, clearance)
            .map(|principal| principal.with_allowed_classes(allowed_classes))
    }
}

/// The checkpoint a Trigger (or the host root) currently edits against.
#[derive(Clone)]
enum Head {
    /// A node known to be in the archive.
    Node(i64),
    /// A committed point handed to the asynchronous writer; its node id
    /// becomes known only once the batch commits.
    Pending(Arc<CachePoint>),
}

/// Context archive host for model rounds. See the module documentation and
/// `docs/ARCHIVE-HOST.md`.
pub struct ArchiveHost {
    archive: Option<Archive>,
    /// Direct-mapped, local to this open archive. No grants, labels,
    /// missing rows or failures are cached.
    lineage_roots: Vec<Option<(i64, i64)>>,
    writer: Option<Arc<Writer>>,
    /// Points handed to the writer that may still owe a commit, so a bounded
    /// restart can re-enqueue exactly the unstamped ones.
    pending: Mutex<Vec<Arc<CachePoint>>>,
    /// Writer restarts attempted after a failed batch (bounded).
    recoveries: u32,
    sql: SqlSource,
    identities: Arc<Identities>,
    heads: Mutex<HashMap<Option<Handle>, Head>>,
    /// Monotonic version per mapped Trigger, bumped whenever `heads` changes
    /// through save/edit/commit. A model round captures this at start; a
    /// changed version makes its commit verify base ancestry, while an
    /// unchanged version permits externally retargeted (e.g. shared cache)
    /// prefixes that are not archive nodes at all.
    head_versions: Mutex<HashMap<Option<Handle>, u64>>,
    /// Monotonic epoch per mapped Trigger, bumped only by head mutations that
    /// are NOT ordinary round commits: save, model-authored Edit, host
    /// context.edit, explicit set_head and checkpoint restore. After this epoch
    /// moves, a pre-barrier plain round must have exact current-head equality
    /// to commit, never merely an ancestor base.
    edit_epochs: Mutex<HashMap<Option<Handle>, u64>>,
    events: Mutex<EventLog>,
    key: Option<[u8; 16]>,
    /// Disk path or host-private temporary file this host opened, so another
    /// component (`Harness`) can open a connection to the same database.
    location: Option<String>,
    /// At most one `Writer::wait_visible` helper thread per host; concurrent
    /// `await_writes` callers wait for that slot instead of spawning more.
    wait_slot: Arc<(Mutex<WaitSlot>, Condvar)>,
    /// Cleanup guard for the private temporary file backing `ephemeral`
    /// (`None` for a caller-supplied durable path and for an unwired host).
    temp_files: Option<Arc<TempArchiveFiles>>,
    /// Last [`QUERY_WATERMARKS`] SQL reads answered by this host.
    query_log: Mutex<VecDeque<QueryWatermark>>,
    /// Optional scheduler wake-up called by the writer thread when a batch
    /// commits (or the writer stops). The resident host installs its
    /// StopHandle::wake here so an idle loop is notified the moment SQL change
    /// polling has something new to read, without a periodic 1 ms or 1 s poll.
    wake: Option<history::WriterNotifier>,
}

/// Owns the private SQLite temporary database used to emulate an in-memory
/// archive with real WAL. It is cloned into every `Archive` connection (host
/// reader, writer thread, Harness) and into the host, so Drop removes the
/// database and its `-wal`/`-shm` sidecars only after the last connection is
/// closed. Shared-cache `:memory:` cannot use WAL and returns SQLITE_LOCKED
/// from the writer when another connection reads; a private WAL file gives
/// ordinary busy handling with no shared-cache table locks.
struct TempArchiveFiles {
    path: std::path::PathBuf,
}

impl Drop for TempArchiveFiles {
    fn drop(&mut self) {
        for suffix in ["-wal", "-shm", "-journal", "", ".revocations"] {
            let mut path = self.path.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(path));
        }
    }
}

static NEXT_TEMP_ARCHIVE: AtomicU64 = AtomicU64::new(0);

/// Name prefix of every host-private temporary archive. The process id is part
/// of the name (`hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite`) so a later
/// start can tell a leftover of a dead process from a live host's file.
pub const TEMP_ARCHIVE_PREFIX: &str = "hyperreact-archive-host-";
const TEMP_ARCHIVE_SUFFIXES: [&str; 5] = ["", "-wal", "-shm", "-journal", ".revocations"];

/// The `.sqlite` file name (no directory) a temp entry belongs to, or `None`
/// when the name is not one of our temp archive files or sidecars.
fn temp_archive_base(name: &str) -> Option<&str> {
    let index = name.find(".sqlite")?;
    let base = &name[..index + ".sqlite".len()];
    let tail = &name[index + ".sqlite".len()..];
    if !base.starts_with(TEMP_ARCHIVE_PREFIX)
        || !matches!(tail, "" | "-wal" | "-shm" | "-journal" | ".revocations")
    {
        return None;
    }
    let mut parts = base[TEMP_ARCHIVE_PREFIX.len()..]
        .strip_suffix(".sqlite")?
        .split('-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let _id: u64 = parts.next()?.parse().ok()?;
    let nonce = parts.next()?;
    if pid == 0
        || parts.next().is_some()
        || nonce.is_empty()
        || !nonce.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(base)
}

fn temp_archive_pid(base: &str) -> Option<u32> {
    base.strip_prefix(TEMP_ARCHIVE_PREFIX)?
        .strip_suffix(".sqlite")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

use crate::checkpoint::process_alive;

/// Sweep host-private temporary archives in the process temp directory that
/// belong to processes that no longer exist. Called before every new
/// `ephemeral` host opens its file: a hard-killed process cannot run its
/// cleanup guard, so its database and sidecars would otherwise stay in
/// `%TEMP%` for ever. Only files named
/// `hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite` with a dead pid are
/// removed; files of live processes (including this one) and unrelated files
/// are untouched. Returns the number of database files removed.
pub fn sweep_stale_ephemeral_archives() -> usize {
    sweep_stale_ephemeral_in(&std::env::temp_dir())
}

fn sweep_stale_ephemeral_in(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut bases: HashMap<std::path::PathBuf, u32> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(base) = temp_archive_base(name) else {
            continue;
        };
        let Some(pid) = temp_archive_pid(base) else {
            continue;
        };
        bases.insert(dir.join(base), pid);
    }
    let mut swept = 0;
    for (base, pid) in bases {
        if pid == std::process::id() || process_alive(pid) != Some(false) {
            continue;
        }
        let mut removed = false;
        for suffix in TEMP_ARCHIVE_SUFFIXES {
            let mut path = base.clone().into_os_string();
            path.push(suffix);
            if std::fs::remove_file(std::path::PathBuf::from(path)).is_ok() {
                removed = true;
            }
        }
        if removed {
            swept += 1;
        }
    }
    swept
}

fn private_temp_archive_path() -> Result<std::path::PathBuf, Error> {
    let dir = std::env::temp_dir();
    // Sweep dead processes' leftovers before allocating a new file; a live
    // host's file is never touched (its pid answers as alive, and this process
    // never removes its own pid's files). Failure to read the directory is not
    // fatal here: the create_new below reports the real error.
    let _ = sweep_stale_ephemeral_in(&dir);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for _ in 0..128 {
        let id = NEXT_TEMP_ARCHIVE.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "hyperreact-archive-host-{}-{id}-{nonce}.sqlite",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(Error::QueryFailed(format!(
                    "cannot create temporary archive file {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Err(Error::QueryFailed(
        "cannot allocate a unique temporary archive file".into(),
    ))
}

#[derive(Default)]
struct WaitSlot {
    busy: bool,
}

/// Releases the single waiter slot on every exit path of the helper thread.
struct WaitDone(Arc<(Mutex<WaitSlot>, Condvar)>);

impl Drop for WaitDone {
    fn drop(&mut self) {
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .busy = false;
        self.0.1.notify_all();
    }
}

impl ArchiveHost {
    /// Open a disk archive and start its asynchronous writer. Both
    /// connections share the WAL database; `open` creates it when needed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let location = path.as_ref().to_string_lossy().into_owned();
        let reader = Archive::open_host(&location).map_err(history_error)?;
        let writer = Archive::open_host(&location).map_err(history_error)?;
        Self::with_archive(reader, writer, Some(location), None)
    }

    /// The default archive mode: a host-private EPHEMERAL SQLite file in the
    /// process temporary directory (`%TEMP%` on Windows), with real WAL and
    /// `synchronous=OFF`. It is written to disk although the host deletes it
    /// on a clean exit. Each call gets its own unique file: concurrent host
    /// reads and writer batches follow ordinary WAL locking (not the
    /// shared-cache `:memory:` table locks that return SQLITE_LOCKED).
    ///
    /// Leftovers of a process that was killed before its cleanup guard ran
    /// are swept here (see [`sweep_stale_ephemeral_archives`]); files of a
    /// live process are never touched. The file and its sidecars are removed
    /// when the host and every connection to it have dropped.
    pub fn ephemeral() -> Result<Self, Error> {
        let path = private_temp_archive_path()?;
        let files = Arc::new(TempArchiveFiles { path: path.clone() });
        let location = path.to_string_lossy().into_owned();
        let reader = Archive::open_temporary_host(&location).map_err(history_error)?;
        let writer = Archive::open_temporary_host(&location).map_err(history_error)?;
        Self::with_archive(reader, writer, Some(location), Some(files))
    }

    /// Old name of [`ArchiveHost::ephemeral`]. `in_memory` has always meant a
    /// temporary file since W6-r4; call `ephemeral` so the on-disk lifetime is
    /// visible at the call site. This alias is kept for existing callers.
    pub fn in_memory() -> Result<Self, Error> {
        Self::ephemeral()
    }

    /// A private temporary archive whose SQLite pages are capped, for the
    /// disk-full regression: the writer fails with SQLITE_FULL once the cap is
    /// reached instead of filling the real disk. Documentation-hidden test
    /// hook; not an application entry point.
    #[doc(hidden)]
    pub fn ephemeral_limited(pages: u32) -> Result<Self, Error> {
        let path = private_temp_archive_path()?;
        let files = Arc::new(TempArchiveFiles { path: path.clone() });
        let location = path.to_string_lossy().into_owned();
        let reader = Archive::open_temporary(&location).map_err(history_error)?;
        let writer = Archive::open_temporary(&location).map_err(history_error)?;
        // SQLite's page cap is per connection: cap both the reader and the
        // writer (the writer is the one that must fail with SQLITE_FULL).
        reader.limit_pages(pages).map_err(history_error)?;
        writer.limit_pages(pages).map_err(history_error)?;
        Self::with_archive(reader, writer, Some(location), Some(files))
    }

    /// A host with no archive. `edit`, `commit`, `save` and `sql_query`
    /// answer `NoArchive`; `query` answers `NotWired` with the no-archive
    /// reason; `await_writes` and `caught_up` answer false.
    pub fn unwired() -> Self {
        let identities = Arc::new(Identities::default());
        let table = Arc::clone(&identities);
        let sql = SqlSource::with_options(
            move |turn: &Turn| table.resolve(turn.source(), turn.ring()),
            TextLimits::default(),
            crate::sql_source::MAX_WAIT,
        );
        Self {
            archive: None,
            writer: None,
            lineage_roots: Vec::new(),
            pending: Mutex::new(Vec::new()),
            recoveries: 0,
            sql,
            identities,
            heads: Mutex::new(HashMap::new()),
            head_versions: Mutex::new(HashMap::new()),
            edit_epochs: Mutex::new(HashMap::new()),
            events: Mutex::new(EventLog::default()),
            key: None,
            location: None,
            wait_slot: Arc::new((Mutex::new(WaitSlot::default()), Condvar::new())),
            temp_files: None,
            query_log: Mutex::new(VecDeque::new()),
            wake: None,
        }
    }

    fn with_archive(
        mut reader: Archive,
        mut writer_archive: Archive,
        location: Option<String>,
        temp_files: Option<Arc<TempArchiveFiles>>,
    ) -> Result<Self, Error> {
        if let Some(files) = &temp_files {
            reader = reader.with_cleanup(files.clone());
            writer_archive = writer_archive.with_cleanup(files.clone());
        }
        // A durable revocation intent left by a failed DELETE (or a crash
        // right after it) must stay fail-closed from the first connection
        // this host hands out. Mark the still-matching grant ids before the
        // writer or any reader/Harness connection exists; a stale intent is
        // forgotten here. Raw `history::Archive::open` does not do this.
        reader.adopt_pending_revocation_blocks().map_err(history_error)?;
        let key = reader.key();
        let identities = Arc::new(Identities::default());
        let table = Arc::clone(&identities);
        let sql = SqlSource::with_options(
            move |turn: &Turn| table.resolve(turn.source(), turn.ring()),
            TextLimits::default(),
            crate::sql_source::MAX_WAIT,
        );
        let writer = Arc::new(Writer::start(writer_archive, WRITE_QUEUE));
        Ok(Self {
            archive: Some(reader),
            writer: Some(writer),
            lineage_roots: Vec::new(),
            pending: Mutex::new(Vec::new()),
            recoveries: 0,
            sql,
            identities,
            heads: Mutex::new(HashMap::new()),
            head_versions: Mutex::new(HashMap::new()),
            edit_epochs: Mutex::new(HashMap::new()),
            events: Mutex::new(EventLog::default()),
            key: Some(key),
            location,
            wait_slot: Arc::new((Mutex::new(WaitSlot::default()), Condvar::new())),
            temp_files,
            query_log: Mutex::new(VecDeque::new()),
            wake: None,
        })
    }

    /// Install (or clear) the wake-up the writer thread calls after every
    /// committed batch and when it stops. The resident host passes its
    /// StopHandle::wake here; recovering the writer keeps the same notifier.
    pub fn set_wake_notifier(&mut self, notifier: Option<history::WriterNotifier>) {
        self.wake = notifier.clone();
        if let Some(writer) = self.writer.as_ref() {
            writer.set_notifier(notifier);
        }
    }

    /// The writer wired into this host, for the Host's non-blocking dynamic
    /// SQL scheduling (`Writer::visible` only). Crate-private: embedders see
    /// writer state through the existing public probes.
    pub(crate) fn writer(&self) -> Option<&Arc<Writer>> {
        self.writer.as_ref()
    }

    /// SQL read watermark records in decision order, oldest first. At most
    /// 256 are kept. See [`QueryWatermark`].
    pub fn query_watermarks(&self) -> Vec<QueryWatermark> {
        self.query_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Forget every recorded SQL read watermark.
    pub fn clear_query_watermarks(&self) {
        self.query_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn record_query(&self, record: QueryWatermark) {
        let mut log = self.query_log.lock().unwrap_or_else(PoisonError::into_inner);
        while log.len() >= QUERY_WATERMARKS {
            log.pop_front();
        }
        log.push_back(record);
    }

    /// The last failure that stopped the writer, if any (SQLite's message).
    pub fn writer_failure(&self) -> Option<String> {
        self.writer.as_ref().and_then(|writer| writer.failure())
    }

    /// The writer's ticket watermark `(queued, done)`: total points accepted
    /// by [`ArchiveHost::commit`] and total points a committed batch made
    /// visible. The `done` counter advances once per committed batch, so a
    /// host loop can observe that a stop-wait was ended by a writer completion
    /// (generation changed and `done` advanced) rather than by a timer or an
    /// external wake. `(0, 0)` when unwired.
    pub fn writer_watermark(&self) -> (u64, u64) {
        self.writer.as_ref().map_or((0, 0), |writer| writer.watermark())
    }

    /// Whether an archive and its writer are wired into this host.
    pub fn is_wired(&self) -> bool {
        self.archive.is_some() && self.writer.is_some()
    }

    /// Identity of the archive these nodes live in, when wired.
    pub fn key(&self) -> Option<[u8; 16]> {
        self.key
    }

    /// The database location this host opened: a caller-supplied disk path or
    /// the host-private temporary file (`%TEMP%/hyperreact-archive-host-*`).
    /// It is always a real file; `None` when unwired.
    pub fn location(&self) -> Option<&str> {
        self.location.as_deref()
    }

    /// Open another connection to the same archive. `Harness::set_archive`
    /// takes an owned `Archive`; for a durable archive this is a second WAL
    /// connection to `archive.path`, for an ephemeral host it is a second WAL
    /// connection to the same private temporary file (sharing its cleanup
    /// guard). Relative paths resolve against the current working directory,
    /// so the host should be opened with an absolute path if the process may
    /// change directory.
    pub fn open_connection(&self) -> Result<Archive, Error> {
        let location = self.location.as_deref().ok_or(Error::NoArchive)?;
        let mut reader = match &self.temp_files {
            Some(files) => Archive::open_temporary(location)
                .map_err(history_error)?
                .with_cleanup(files.clone()),
            None => Archive::open(location).map_err(history_error)?,
        };
        reader.share_read_failures(self.archive.as_ref().ok_or(Error::NoArchive)?);
        Ok(reader)
    }

    pub(crate) fn mark_failed_read_revoke(&self, id: i64, holder: Option<&str>) {
        if let Some(archive) = self.archive.as_ref() {
            archive.mark_failed_read_revoke(id, holder);
        }
    }

    /// Durable revocation intents still waiting for their grant row to be
    /// reclaimed. `Host` restores its `PendingRevoke` bookkeeping from this at
    /// startup so the next reconciliation retries the DELETE.
    pub(crate) fn pending_grant_revocations(&self) -> Result<Vec<history::PendingGrantRevocation>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.pending_grant_revocations().map_err(history_error)
    }

    /// Delete one grant as the trusted host with a durable revocation
    /// intent. Returns `Err` when the revoked row could not be reclaimed: the
    /// intent then remains in SQLite and the caller keeps the id blocked (and
    /// retried) instead of reporting success.
    pub(crate) fn revoke_read_grant(&mut self, id: i64) -> Result<bool, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.revoke_grant_with_intent(id).map_err(history_error)
    }

    /// Mount a connection to this same archive into `harness` for node-anchor
    /// resolution (`tg new C<id>`, `context.anchor: "node:<id>"`). Call once
    /// at startup before any `tg` command. Keep clearances in sync: whenever
    /// the host calls `Harness::set_clearance(h, n)`, call
    /// [`ArchiveHost::set_clearance`] with the same pair.
    pub fn attach_harness(&self, harness: &mut crate::harness::Harness) -> Result<(), Error> {
        let archive = self.open_connection()?;
        harness.set_archive(Some(archive));
        Ok(())
    }

    /// Register a named read-only SQL Program for `sql:<name>` input blocks.
    pub fn register(&mut self, name: &str, program: Program) -> Result<(), Reject> {
        self.sql.register(name, program)
    }

    /// Remove a named SQL Program; later blocks naming it are not wired.
    pub fn unregister(&mut self, name: &str) -> bool {
        self.sql.unregister(name)
    }

    /// The underlying SQL text source (limits, names, change detection is
    /// deliberately not part of this host).
    pub fn sql(&self) -> &SqlSource {
        &self.sql
    }

    /// Override the principal a Trigger handle resolves to. The host root is
    /// always `Principal::host()` and cannot be overridden.
    pub fn set_principal(&mut self, trigger: Handle, principal: Principal) {
        self.identities
            .principals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, principal);
    }

    /// The highest node clearance a Trigger reaches; zero until set.
    pub fn set_clearance(&mut self, trigger: Handle, clearance: u8) {
        self.identities
            .clearances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, clearance);
    }

    /// The semantic content categories this Trigger may read; none until set.
    /// The host-only setter is the embedder counterpart of the configuration
    /// field `triggers[].content_classes`; changing it affects later reads.
    pub fn set_content_classes(&mut self, trigger: Handle, classes: ContentClass) {
        self.identities
            .classes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, classes);
    }


    /// Export the host-only ArchiveHost identity tables as one validated row per
    /// handle: optional principal override plus the effective clearance/class
    /// maps Host's dual setters keep in sync with the Harness.
    pub(crate) fn checkpoint_identities(&self) -> Vec<crate::checkpoint::ArchiveIdentityCheckpoint> {
        use std::collections::{BTreeSet, HashMap};
        let principals: HashMap<Handle, Principal> = self.identities.principals.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let clearances: HashMap<Handle, u8> = self.identities.clearances.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let classes: HashMap<Handle, ContentClass> = self.identities.classes.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let mut by_id: HashMap<String, Handle> = HashMap::new();
        let mut ids: BTreeSet<String> = BTreeSet::new();
        for handle in principals.keys().chain(clearances.keys()).chain(classes.keys()) {
            let id = crate::harness::id(*handle);
            by_id.insert(id.clone(), *handle);
            ids.insert(id);
        }
        ids.into_iter().map(|id| {
            let handle = by_id[&id];
            let principal = principals.get(&handle).map(|p| crate::checkpoint::ArchivePrincipalCheckpoint {
                id: p.id().to_owned(), ring: ring_wire(p.ring()).to_owned(), clearance: p.clearance(),
                allowed_classes: p.allowed_classes(), host: p.is_host(),
            });
            crate::checkpoint::ArchiveIdentityCheckpoint {
                handle: crate::checkpoint::HandleCheckpoint { kernel: handle.kernel, slot: handle.slot, generation: handle.generation },
                principal, clearance: clearances.get(&handle).copied().unwrap_or(0),
                content_classes: classes.get(&handle).copied().unwrap_or_default(),
            }
        }).collect()
    }

    /// Restore ArchiveHost identity tables. `None` is a pre-P05 snapshot: both
    /// sides fail closed to zero clearance/no classes. `Some` must be complete
    /// and every principal override must reconstruct as a valid Principal.
    pub(crate) fn restore_identity_checkpoint(&mut self, entries: Option<&[crate::checkpoint::ArchiveIdentityCheckpoint]>) -> Result<(), String> {
        let mut principals = HashMap::new();
        let mut clearances = HashMap::new();
        let mut classes = HashMap::new();
        if let Some(entries) = entries {
            for entry in entries {
                let handle = Handle { kernel: entry.handle.kernel, slot: entry.handle.slot, generation: entry.handle.generation };
                if clearances.insert(handle, entry.clearance).is_some() {
                    return Err(format!("duplicate archive identity handle T{}.{}", handle.slot + 1, handle.generation));
                }
                classes.insert(handle, entry.content_classes);
                if let Some(p) = &entry.principal {
                    let ring = ring_from_wire(&p.ring).ok_or_else(|| format!("unknown archive principal ring {}", p.ring))?;
                    let principal = if p.host {
                        if p.id != "host" || ring != Ring::System || p.clearance != u8::MAX || p.allowed_classes != ContentClass::ALL {
                            return Err("invalid host archive principal override".to_owned());
                        }
                        Principal::host()
                    } else {
                        if p.id.is_empty() || p.id == "host" { return Err("invalid archive principal override id".to_owned()); }
                        Principal::new(p.id.clone(), ring, p.clearance).ok_or_else(|| "invalid archive principal override".to_owned())?.with_allowed_classes(p.allowed_classes)
                    };
                    principals.insert(handle, principal);
                }
            }
        }
        *self.identities.principals.lock().unwrap_or_else(PoisonError::into_inner) = principals;
        *self.identities.clearances.lock().unwrap_or_else(PoisonError::into_inner) = clearances;
        *self.identities.classes.lock().unwrap_or_else(PoisonError::into_inner) = classes;
        Ok(())
    }
    /// The principal a round acts as: the trusted host for the root, the
    /// derived (or overridden) principal for a Trigger. `None` when the
    /// derived identity is not a valid principal.
    pub fn principal(&self, round: &RoundRef) -> Option<Principal> {
        match round.trigger {
            None => Some(Principal::host()),
            Some(handle) => self.identities.resolve(handle, round.ring),
        }
    }

    /// Map `trigger` (or the host root for `None`) to an existing node.
    pub fn set_head(&mut self, trigger: Option<Handle>, node: i64) -> Result<(), Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        if archive.node(node).map_err(history_error)?.is_none() {
            return Err(Error::UnknownNode(node));
        }
        self.heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, Head::Node(node));
        // Host-selected heads (context.edit, recovery/restore, explicit
        // set_head) are edit barriers even when the selected node is a
        // descendant of a pre-existing ordinary round's base. Bump the version
        // too so every in-flight round sees the barrier, and commit requires
        // exact head equality whenever the edit epoch moved.
        self.bump_head_version(trigger);
        self.bump_edit_epoch(trigger);
        Ok(())
    }

    /// The node currently mapped to `trigger` (or the host root), if it is
    /// visible. A commit still owed by the asynchronous writer answers `None`
    /// until it commits; an older head is never returned in its place.
    pub fn head(&self, trigger: Option<Handle>) -> Option<i64> {
        let head = self
            .heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&trigger)?
            .clone();
        match head {
            Head::Node(id) => Some(id),
            Head::Pending(point) => self.stored_id(&point),
        }
    }

    /// The node id stamped on `point` by this archive, once committed.
    fn stored_id(&self, point: &CachePoint) -> Option<i64> {
        let key = self.key?;
        let storage = point.storage.lock().unwrap_or_else(PoisonError::into_inner);
        storage
            .iter()
            .find(|(stamp, _)| *stamp == key)
            .map(|(_, id)| *id)
    }

    /// Branch root carried by one still-live whole-branch archive grant row.
    /// The ledger re-checks this exact row, not merely "some grant reaches the
    /// old branch": an explicitly revoked SQL row must never be reissued just
    /// because a sibling grant remains live.
    pub(crate) fn live_grant(&self, holder: &str, id: i64, verb: Verb) -> Option<history::Grant> {
        let archive = self.archive.as_ref()?;
        let grants = archive.live_grants_of(holder).ok()?;
        grants.into_iter().find(|g| g.id == id && g.verb == verb && g.scope == history::Scope::Branch)
    }
    /// Fresh, ordered by grant primary key. A failed read supplies no
    /// authority. Used only within a single reconciliation pass.
    pub(crate) fn live_holder_rows(&self, holder: &str) -> Vec<history::Grant> {
        self.archive.as_ref()
            .and_then(|archive| archive.live_grants_of(holder).ok())
            .unwrap_or_default()
    }

    /// All still-live rows for one holder and verb (including node-scoped and
    /// field-restricted rows; callers apply their own exact legacy filter).
    pub(crate) fn live_grants_of(&self, holder: &str, verb: Verb) -> Vec<history::Grant> {
        let Some(archive) = self.archive.as_ref() else { return Vec::new(); };
        archive.live_grants_of(holder).map(|grants| grants.into_iter().filter(|g| g.verb == verb).collect()).unwrap_or_default()
    }
    /// One live row by primary key regardless of holder/verb/scope. Used only
    /// to classify whether a mismatched ledger id was reused by an unrestricted
    /// whole-branch successor (fail-closed restore rejection) or by an allowed
    /// restricted/foreign row.
    pub(crate) fn live_grant_by_id(&self, id: i64) -> Option<history::Grant> {
        let archive = self.archive.as_ref()?;
        archive.all_live_grants().ok()?.into_iter().find(|g| g.id == id)
    }

    /// The branch root a node belongs to: `edited_into` for an edit node,
    /// otherwise the root of its parent chain.
    pub fn branch_of(&self, node: i64) -> Result<i64, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        branch_of(archive, node)
    }

    /// Trusted host-only prefix reconstruction. This raw read bypasses
    /// principals; model-visible paths must use [`ArchiveHost::prefix_for`],
    /// [`ArchiveHost::turn_prefix_for`] or [`history::Archive::load_for`].
    pub fn prefix(&self, node: i64) -> Result<Arc<CachePoint>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        if archive.node(node).map_err(history_error)?.is_none() {
            return Err(Error::UnknownNode(node));
        }
        archive.load(node).map_err(history_error)
    }

    /// Reconstruct a node prefix as `who`, enforcing that principal's
    /// clearance, category mask and full-field read grants on the node and
    /// every parent-chain node. A non-host caller gets the same
    /// `NotAuthorized` for a missing or protected node; only the trusted host
    /// can distinguish `UnknownNode`.
    pub fn prefix_for(&self, who: &Principal, node: i64) -> Result<Arc<CachePoint>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        if who.is_host() {
            if archive.node(node).map_err(history_error)?.is_none() {
                return Err(Error::UnknownNode(node));
            }
            return archive.load(node).map_err(history_error);
        }
        match archive.load_for(who, node) {
            Ok(prefix) => Ok(prefix),
            Err(history::Error::Denied) => Err(Error::NotAuthorized),
            Err(other) => Err(history_error(other)),
        }
    }

    /// The principal-bound form used by model rounds: resolve the round's
    /// principal, then enforce the same checks as [`ArchiveHost::prefix_for`].
    pub fn turn_prefix_for(&self, round: &RoundRef, node: i64) -> Result<Arc<CachePoint>, Error> {
        let who = self.principal(round).ok_or(Error::NotAuthorized)?;
        self.prefix_for(&who, node)
    }

    /// Host-only read of one node's metadata (including content_classes and
    /// numeric clearance). Not a model surface.
    pub fn node(&self, id: i64) -> Result<Option<history::NodeInfo>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.node(id).map_err(history_error)
    }

    /// Host-only structural prefix chain (root first). Not a model surface.
    pub fn chain(&self, id: i64) -> Result<Vec<i64>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.chain(id).map_err(history_error)
    }

    /// Host-side ACL enumeration under a principal (class/clearance filtered).
    pub fn authorized(&self, who: &Principal, verb: Verb) -> Result<Vec<i64>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.authorized(who, verb).map_err(history_error)
    }

    /// Host-only grant wrapper for embedders/tests that need a node or branch
    /// grant by holder id, with the same durable-revocation semantics as the
    /// underlying Archive.
    pub fn grant(
        &mut self,
        issuer: &Principal,
        holder: &str,
        verb: Verb,
        scope: history::Scope,
        node: i64,
        fields: Option<&[&str]>,
    ) -> Result<i64, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.grant(issuer, holder, verb, scope, node, fields).map_err(history_error)
    }

    /// Host-only read-only nested field path grant wrapper (PHASE142 Candidate3).
    /// Same host/verb/scope/bounds/durable-revocation semantics as Archive::grant_paths;
    /// legacy grant(...) above remains literal top-level v1 fields.
    pub fn grant_paths(
        &mut self,
        issuer: &Principal,
        holder: &str,
        verb: Verb,
        scope: history::Scope,
        node: i64,
        paths: &[&str],
    ) -> Result<i64, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.grant_paths(issuer, holder, verb, scope, node, paths).map_err(history_error)
    }

    /// Host-only numeric clearance/creator label (existing T-C1 API exposed on
    /// the host wrapper). Semantic categories use `label_content`.
    pub fn label(&mut self, node: i64, creator: Option<&str>, clearance: Option<u8>) -> Result<(), Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.label(node, creator, clearance).map_err(history_error)
    }

    /// Host-only semantic label edit (add then remove bits), audited by the
    /// archive. Non-host principals are refused with `NotAuthorized`.
    pub fn label_content(
        &mut self,
        who: &Principal,
        node: i64,
        add: ContentClass,
        remove: ContentClass,
    ) -> Result<(), Error> {
        if !who.is_host() {
            return Err(Error::NotAuthorized);
        }
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.label_content(who, node, add, remove).map_err(history_error)
    }

    /// Durable host audit trail for content labels and sanitized projections.
    pub fn content_label_audit(&self) -> Result<Vec<history::ContentLabelAudit>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.content_label_audit().map_err(history_error)
    }

    /// Host-only explicit per-item category label on a leaf node view. Raises
    /// the node's content_classes union monotonically; never lowers it. A
    /// non-host principal is refused and every successful call is audited.
    pub fn label_item(
        &mut self,
        who: &Principal,
        node: i64,
        pos: usize,
        add: ContentClass,
        remove: ContentClass,
    ) -> Result<history::ItemLabelAudit, Error> {
        if !who.is_host() { return Err(Error::NotAuthorized); }
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.label_item(who, node, pos, add, remove).map_err(history_error)
    }

    /// PHASE49 durable evidence digest/high-water mark for item-label metadata.
    pub fn item_label_evidence(&self) -> Result<crate::checkpoint::ItemLabelEvidence, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.item_label_evidence().map_err(history_error)
    }

    /// Durable host audit trail for explicit item-label changes.
    pub fn item_content_label_audit(&self) -> Result<Vec<history::ItemLabelAudit>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        archive.item_content_label_audit().map_err(history_error)
    }


    /// Save a point synchronously on the host thread and map `trigger` to
    /// its node. Use this for an initial prefix or a host-created root; round
    /// commits go through [`ArchiveHost::commit`] instead.
    pub fn save(&mut self, trigger: Option<Handle>, point: &Arc<CachePoint>) -> Result<i64, Error> {
        let id = self.save_prefix(point)?;
        self.heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, Head::Node(id));
        self.bump_head_version(trigger);
        self.bump_edit_epoch(trigger);
        Ok(id)
    }

    /// Persist a recipe prefix without moving a Trigger's head or edit epoch.
    pub(crate) fn save_prefix(&mut self, point: &Arc<CachePoint>) -> Result<i64, Error> {
        self.archive.as_mut().ok_or(Error::NoArchive)?.save(point).map_err(history_error)
    }

    /// Hand one committed round point to the asynchronous writer and map its
    /// Trigger to it. The call returns once the point is queued; its node
    /// becomes visible after [`ArchiveHost::await_writes`]. The queue is
    /// bounded by [`WRITE_QUEUE`]; a full queue refuses the point.
    pub fn commit(&self, trigger: Option<Handle>, point: Arc<CachePoint>) -> Result<(), Error> {
        self.enqueue_commit(&point)?;
        self.publish_commit(trigger, point);
        Ok(())
    }

    /// A durable Host keeps the previous head until the point can also be
    /// named by the Trigger recipes in the same checkpoint.
    pub(crate) fn enqueue_commit(&self, point: &Arc<CachePoint>) -> Result<(), Error> {
        #[cfg(test)]
        if take_archive_handoff_failure() {
            return Err(Error::Rejected("injected archive handoff failure".into()));
        }
        let writer = self.writer.as_ref().ok_or(Error::NoArchive)?;
        self.sql.enqueue(writer, point.clone()).map_err(|error| match error {
            TrySendError::Full(_) => Error::Rejected("archive writer queue is full".into()),
            TrySendError::Disconnected(_) => Error::QueryFailed("archive writer stopped".into()),
        })?;
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            // A point the writer has already stamped is visible and can no
            // longer need re-enqueueing after a later batch fails. Dropping it
            // here keeps the recovery list bounded for callers that commit
            // many points without calling `writes_ready` or `await_writes`.
            pending.retain(|known| self.stored_id(known).is_none());
            pending.push(point.clone());
            debug_assert!(
                pending.len() <= WRITE_QUEUE + history::WRITER_BATCH,
                "at most the bounded channel plus one writer batch can stay unstamped"
            );
        }
        Ok(())
    }

    pub(crate) fn publish_commit(&self, trigger: Option<Handle>, point: Arc<CachePoint>) {
        self.heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trigger, Head::Pending(point));
        self.bump_head_version(trigger);
    }

    fn bump_head_version(&self, trigger: Option<Handle>) {
        let mut versions = self
            .head_versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let version = versions.entry(trigger).or_insert(0);
        *version = version.wrapping_add(1);
    }

    /// Version of the Trigger's mapped head, bumped by save, edit and commit.
    /// Captured at model-round start to decide whether commit ancestry needs
    /// checking (an external retarget without an archive change stays legal).
    pub fn head_version(&self, trigger: Option<Handle>) -> u64 {
        self.head_versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&trigger)
            .copied()
            .unwrap_or(0)
    }

    fn bump_edit_epoch(&self, trigger: Option<Handle>) {
        let mut epochs = self
            .edit_epochs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let epoch = epochs.entry(trigger).or_insert(0);
        *epoch = epoch.wrapping_add(1);
    }

    /// Epoch of non-commit head edits (save/model Edit/host context.edit/
    /// set_head/recovery). Ordinary round commits do not bump it.
    pub fn edit_epoch(&self, trigger: Option<Handle>) -> u64 {
        self.edit_epochs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&trigger)
            .copied()
            .unwrap_or(0)
    }

    /// Whether a round's base point is exactly the currently mapped head
    /// (same pending Arc or same stamped node id), not merely an ancestor.
    /// Used by the edit barrier and by follow=true ordinary commits: a late
    /// old-base round must never create a sibling that replaces the head.
    pub fn head_matches_exact(&self, trigger: Option<Handle>, base: &CachePoint) -> bool {
        let head = self
            .heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&trigger)
            .cloned();
        match head {
            Some(Head::Node(id)) => self.stored_id(base) == Some(id),
            Some(Head::Pending(point)) => {
                std::ptr::eq(point.as_ref(), base)
                    || self
                        .stored_id(&point)
                        .zip(self.stored_id(base))
                        .is_some_and(|(head, base)| head == base)
            }
            None => false,
        }
    }

    /// Whether every point handed to the writer through this host has been
    /// committed. Never blocks and starts no thread.
    pub fn caught_up(&self) -> bool {
        match (&self.writer, &self.sql) {
            (Some(writer), sql) => sql.caught_up(writer),
            _ => false,
        }
    }

    /// Non-blocking progress check for the host loop: true once every point
    /// enqueued through this host is visible and the SQL source has recorded
    /// that coverage. When the writer has already settled, this records the
    /// barrier immediately; it never waits for a pending batch and starts no
    /// thread. A false answer means the host should retry later.
    pub fn writes_ready(&self) -> bool {
        let (Some(writer), sql) = (self.writer.as_ref(), &self.sql) else {
            return false;
        };
        if sql.caught_up(writer) {
            self.prune_pending();
            return true;
        }
        if writer.settled() {
            let ready = sql.barrier(writer);
            if ready {
                self.prune_pending();
            }
            return ready;
        }
        false
    }

    pub(crate) fn begin_context_read(&self) -> Option<Box<ContextRead>> {
        let writer = self.writer.as_ref()?;
        let pending = self.sql.progress(writer).0;
        Some(Box::new(ContextRead {
            writer: Arc::downgrade(writer),
            required: writer.watermark().0,
            pending,
        }))
    }

    /// On recovery all outstanding writes have been re-enqueued. Rebind
    /// once to the replacement queue without resetting the round's timeout.
    pub(crate) fn context_ready(&self, read: &mut Option<Box<ContextRead>>) -> bool {
        let Some(writer) = self.writer.as_ref() else { return false };
        if read.as_ref().is_none_or(|r| r.writer.as_ptr() != Arc::as_ptr(writer)) {
            *read = self.begin_context_read();
        }
        read.as_ref().is_some_and(|r| self.context_visible(r))
    }

    fn context_visible(&self, read: &ContextRead) -> bool {
        self.writer.as_ref().is_some_and(|writer| {
            read.writer.as_ptr() == Arc::as_ptr(writer)
                && !writer.failed()
                && writer.watermark().1 >= read.required
        })
    }

    /// A deferred input has already started its read. Later enqueues are
    /// not dependencies. Keep their global coverage untouched, and recheck
    /// the current principal and SQL wiring when actually running the query.
    pub(crate) fn deferred_query(&self, turn: &Turn, block: SqlBlock, read: &ContextRead) -> SqlText {
        let (Some(archive), Some(writer)) = (&self.archive, &self.writer) else {
            return SqlText::NotWired("no archive is wired into this host".into());
        };
        if !self.context_visible(read)
            || !self.sql.cover_visible_prefix(writer, read.pending, read.required)
        {
            return SqlText::Failed("not yet visible".into());
        }
        let text = self.sql.text_for(turn, block, archive);
        self.record_query(QueryWatermark {
            kind: "context",
            state: sql_text_state(&text),
            required: read.required,
            visible_tickets: writer.watermark().1,
            covered: self.sql.progress(writer).1,
            pending: read.pending,
            visible_version: writer.visible(),
            waited_us: 0,
        });
        text
    }

    /// Drop stamped points from the bounded recovery list so a resident host
    /// keeps only writes the writer has not yet made visible.
    fn prune_pending(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|point| self.stored_id(point).is_none());
    }

    /// Whether a point handed to this host is still unstamped (possibly
    /// belonging to a stopped writer). Never blocks and starts no thread.
    pub fn has_unwritten(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|point| self.stored_id(point).is_none())
    }

    /// Number of points retained for recovery. Stamped points are pruned by
    /// the next commit, `await_writes` success or `writes_ready`, so a
    /// caught-up host keeps zero even when it never drains anything else.
    pub fn pending_points(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Non-blocking preflight before a kernel branch commit: it returns an
    /// explicit error when the archive writer is stopped or its bounded queue
    /// is full, so a host never pretends a point was archived when it was not.
    pub fn commit_ready(&self) -> Result<(), Error> {
        let writer = self.writer.as_ref().ok_or(Error::NoArchive)?;
        if writer.failed() {
            return Err(Error::Rejected("archive writer failed; the commit was not queued".into()));
        }
        if writer.stopped() {
            return Err(Error::QueryFailed("archive writer stopped".into()));
        }
        if !writer.has_room() {
            return Err(Error::Rejected("archive writer queue is full; the commit was not queued".into()));
        }
        Ok(())
    }

    /// Non-blocking temporary backpressure: the writer is alive but its bounded
    /// queue cannot accept another point yet. A host model round must keep its
    /// turn/suffix/output untouched and retry on a later step instead of
    /// aborting; the writer's existing completion notifier wakes that step.
    /// A failed/stopped writer is NOT reported here; commit_ready names it as an
    /// explicit terminal error.
    pub(crate) fn commit_backpressure(&self) -> bool {
        let Some(writer) = self.writer.as_ref() else {
            return false;
        };
        !writer.stopped() && !writer.has_room()
    }

    /// Compare the committed base prefix of a model round with this
    /// Trigger's mapped head. A round may commit only from the current head
    /// or from one of its ancestors (a follow=false sibling at the same
    /// anchor). After an Edit publishes a new node, an older in-flight
    /// prefix - including a plain round with no Edit intent - is stale and
    /// must be refused before the kernel branch is created, so a late commit
    /// cannot overwrite the winning edit in the head or the next prefix.
    pub fn commit_conflict(
        &self,
        trigger: Option<Handle>,
        base: &Arc<CachePoint>,
    ) -> Option<String> {
        let archive = self.archive.as_ref()?;
        let head = self
            .heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&trigger)
            .cloned()?;
        match head {
            Head::Node(head_id) => {
                let Some(base_id) = self.stored_id(base) else {
                    return Some(format!(
                        "stale archive commit: base point has no stored node id against head {head_id}"
                    ));
                };
                if base_id == head_id {
                    return None;
                }
                match archive.chain(head_id) {
                    Ok(chain) if chain.contains(&base_id) => None,
                    _ => Some(format!(
                        "stale archive commit: base node {base_id} is not current head {head_id} or its ancestor"
                    )),
                }
            }
            Head::Pending(point) => {
                // The previous commit may still be in flight (unstamped).
                // Accept the pending point itself or a parent in its chain,
                // matching Arc identity while pending and stored id once
                // stamped, exactly like the single-threaded round sequence.
                let mut current = Some(&point);
                while let Some(step) = current {
                    if Arc::ptr_eq(step, base) {
                        return None;
                    }
                    if let (Some(head_id), Some(base_id)) =
                        (self.stored_id(step), self.stored_id(base))
                        && head_id == base_id
                    {
                        return None;
                    }
                    current = step.parent();
                }
                Some("stale archive commit: base point is not the pending head or its ancestor".into())
            }
        }
    }

    /// Whether a writer is still working on points this host enqueued. Used
    /// by the scheduler wake calculation; a failed writer is settled and is
    /// not reported as in progress (it will never finish on its own).
    pub fn writes_in_progress(&self) -> bool {
        let (Some(writer), sql) = (self.writer.as_ref(), &self.sql) else {
            return false;
        };
        !sql.caught_up(writer) && !writer.settled()
    }

    /// Whether the current writer stopped before committing its queue.
    pub fn writer_failed(&self) -> bool {
        self.writer.as_ref().is_some_and(|writer| writer.failed())
    }

    /// Restart a failed writer on a fresh connection and re-enqueue every point
    /// this host handed it that is still unstamped. The caller bounds attempts
    /// (the host retries at most once per its bounded wait interval and the SQL
    /// round has a hard visibility deadline). The next successful barrier
    /// records coverage, so no stale value is ever served.
    pub fn recover_writer(&mut self) -> bool {
        if !self.writer_failed() {
            return false;
        }
        let Some(location) = self.location.clone() else {
            return false;
        };
        self.recoveries += 1;
        let opened = match &self.temp_files {
            Some(files) => Archive::open_temporary(&location).map(|archive| archive.with_cleanup(files.clone())),
            None => Archive::open(&location),
        };
        let Ok(connection) = opened else {
            return false;
        };
        let pending: Vec<Arc<CachePoint>> = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|point| self.stored_id(point).is_none())
            .cloned()
            .collect();
        let fresh = Writer::start(connection, WRITE_QUEUE);
        // The recovered writer must wake the host exactly like the original.
        fresh.set_notifier(self.wake.clone());
        for point in pending {
            if self.sql.enqueue(&fresh, point).is_err() {
                return false;
            }
        }
        self.writer = Some(Arc::new(fresh));
        true
    }

    /// How many writer restarts this host has performed (diagnostics).
    pub fn writer_restarts(&self) -> u32 {
        self.recoveries
    }

    /// The archive node id stamped on a point committed through this archive,
    /// once the writer has made it visible. Used by the host to locate the
    /// prefix a round actually runs from without relying on a mutable head.
    pub fn node_of(&self, point: &CachePoint) -> Option<i64> {
        self.stored_id(point)
    }

    /// Host maintenance repeatedly looks up the same published points.
    /// Parent and edited_into are immutable in the append-only archive.
    /// A new point (including an edit) or a reopened archive needs a fresh
    /// lookup. This is structural metadata only, never a permission check.
    pub(crate) fn lineage_root(&mut self, node: i64) -> Result<i64, Error> {
        const SLOTS: usize = 256;
        let index = node as usize % SLOTS;
        if let Some(Some((id, root))) = self.lineage_roots.get(index)
            && *id == node
        {
            return Ok(*root);
        }
        let root = self.branch_root(node)?;
        if self.lineage_roots.is_empty() {
            self.lineage_roots.resize(SLOTS, None);
        }
        self.lineage_roots[index] = Some((node, root));
        Ok(root)
    }

    /// Branch root of an archived node (an edit node is filed into the branch
    /// it edited; a normal node roots its own parent chain).
    pub fn branch_root(&self, node: i64) -> Result<i64, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        branch_of(archive, node)
    }

    /// The Principal a round of `handle`/`ring` queries as, with the host's
    /// clearance table applied.
    pub fn principal_for(&self, handle: Handle, ring: Ring) -> Option<Principal> {
        self.principal(&RoundRef::trigger(handle, ring, 0))
    }

    /// Poll SQL change subscriptions against the shared archive connection.
    /// The detector owns its own SqlSource registry (kept in sync by the host)
    /// and remembers per-subscription fingerprints; this only supplies the
    /// archive view. `None` when no archive is wired.
    pub fn poll_changes(
        &self,
        detector: &mut crate::sql_source::ChangeDetector,
        subscriptions: &[crate::sql_source::Subscription],
        now: u64,
    ) -> Option<Vec<crate::sql_source::Change>> {
        let archive = self.archive.as_ref()?;
        Some(detector.poll(subscriptions, archive, now))
    }

    /// Read-only node provenance (metadata only). Missing and unreadable nodes
    /// both return Ok(None): no existence or content leak. Field-restricted
    /// read grants do not count, matching may_read.
    pub(crate) fn trace_node(
        &self,
        round: &RoundRef,
        node: i64,
    ) -> Result<Option<crate::history::NodeTrace>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        let who = self.principal(round).ok_or(Error::NotAuthorized)?;
        archive.trace_node(&who, node).map_err(history_error)
    }

    /// Edit-index metadata rows visible under the same strict ACL as
    /// select_as: both the edited node and its source must be fully readable,
    /// and the target is nulled when it is outside the caller's scope. Only
    /// metadata columns are returned; callers must summarize ops without
    /// echoing replacement text. Ok(None) is missing-or-unreadable uniformly.
    pub(crate) fn trace_edits(
        &self,
        round: &RoundRef,
        node: i64,
    ) -> Result<Option<Vec<Vec<Value>>>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        let who = self.principal(round).ok_or(Error::NotAuthorized)?;
        if archive.node(node).map_err(history_error)?.is_none()
            || !archive.may_read(&who, node).map_err(history_error)?
        {
            return Ok(None);
        }
        let binding = node.to_string();
        let rows = archive
            .select_as(
                &who,
                "SELECT id,node,source,target,kind,pos,part,ops,actor,authority,edit_grant,read_grant,write_grant,at FROM edit_index WHERE node=?1 OR source=?1 ORDER BY id LIMIT 51",
                &[binding.as_str()],
            )
            .map_err(|error| match error {
                crate::history::Error::Denied => Error::NotAuthorized,
                other => history_error(other),
            })?;
        Ok(Some(rows))
    }

    /// Live archive grants for who_can. A normal model principal receives
    /// only its own live rows; include_all is used only by the trusted host
    /// surface or after the caller-specific explicit manage-read check.
    pub(crate) fn trace_grants(
        &self,
        round: &RoundRef,
        include_all: bool,
    ) -> Result<Vec<crate::history::Grant>, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        let who = self.principal(round).ok_or(Error::NotAuthorized)?;
        let result = if include_all || who.is_host() {
            archive.all_live_grants()
        } else {
            archive.live_grants_of(who.id())
        };
        result.map_err(history_error)
    }

    /// Highest node id the archive writer has made visible.
    pub fn visible_version(&self) -> i64 {
        self.writer.as_ref().map_or(0, |writer| writer.visible())
    }

    /// Durable evidence for checkpoint compatibility: the highest committed
    /// node id stored in this archive file (not the writer's in-process
    /// visibility counter, which starts at zero on a reopened Host).
    pub fn durable_node_max(&self) -> Result<i64, Error> {
        let Some(archive) = self.archive.as_ref() else { return Ok(0); };
        archive.durable_node_max().map_err(history_error)
    }

    /// Whether the Trigger principal derived from `handle` and `ring` still
    /// reaches `node` with `verb` under the archive ACL. Only grant records and
    /// node ids are read, never item content.
    pub fn reaches(&self, handle: Handle, ring: Ring, node: i64, verb: Verb) -> Result<bool, Error> {
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        let who = self
            .principal(&RoundRef::trigger(handle, ring, node))
            .ok_or(Error::NotAuthorized)?;
        Ok(archive.authorized(&who, verb).map_err(history_error)?.contains(&node))
    }

    /// Whether the principal derived from `handle`/`ring` may read every field
    /// of `node`. Unlike `reaches` (which includes field-restricted projection
    /// authority), this is the full-row `may_read` predicate used before a
    /// whole-branch grant may be carried or preserved.
    pub(crate) fn full_read(&self, handle: Handle, ring: Ring, node: i64) -> bool {
        let Some(archive) = self.archive.as_ref() else { return false; };
        let Some(who) = self.principal(&RoundRef::trigger(handle, ring, node)) else { return false; };
        archive.may_read(&who, node).unwrap_or(false)
    }

    /// Bootstrap or extend a Trigger's own-branch grants on `node`'s branch
    /// root. The host uses this once per Trigger at registration and when a
    /// committed edit opens a new branch root; revocation stays effective
    /// because this only adds grants the caller explicitly asks for.
    pub fn grant_branch_for(
        &mut self,
        handle: Handle,
        ring: Ring,
        node: i64,
        verbs: &[Verb],
    ) -> Result<i64, Error> {
        let _ = self.grant_branch_verbs_for(handle, ring, node, verbs)?;
        let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
        branch_of(archive, node)
    }

    /// The grant-id form of [`ArchiveHost::grant_branch_for`]: returns one
    /// archive grant id per verb so an embedder can revoke exactly the rows it
    /// created for one authorization source without clearing another source.
    pub fn grant_branch_verbs_for(
        &mut self,
        handle: Handle,
        _ring: Ring,
        node: i64,
        verbs: &[Verb],
    ) -> Result<Vec<i64>, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        // Let `Archive::grant` canonicalize a branch scope: passing the node
        // itself records the grant at the branch the node belongs to (the
        // lineage root for a normal commit, which may be a new edit branch).
        let _ = branch_of(archive, node)?;
        let holder = crate::harness::id(handle);
        let mut ids = Vec::with_capacity(verbs.len());
        for verb in verbs {
            let id = archive
                .grant(&Principal::host(), &holder, *verb, history::Scope::Branch, node, None)
                .map_err(history_error)?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Grant one production root Read on the branch a node belongs to and
    /// return the grant id, so a later withdrawal can revoke exactly this
    /// authorization without touching grants the holder obtained elsewhere.
    pub fn grant_read_branch_for(&mut self, holder: Handle, node: i64) -> Result<i64, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        let id = archive
            .grant(
                &Principal::host(),
                &crate::harness::id(holder),
                Verb::Read,
                history::Scope::Branch,
                node,
                None,
            )
            .map_err(history_error)?;
        branch_of(archive, node)?;
        Ok(id)
    }

    /// Revoke one archive grant by its id as the trusted host. This public
    /// helper uses the durable revocation path: the sidecar intent journal is
    /// written and fsync'ed before the main DELETE, derived rows are covered,
    /// and a busy/failed main transaction returns Err with the intent kept.
    pub fn revoke_grant_id(&mut self, id: i64) -> Result<bool, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive.revoke_grant_with_intent(id).map_err(history_error)
    }

    /// Revoke several archive grants by id (the rows one authorization source
    /// created). Returns how many root rows were actually removed. Each id
    /// goes through the durable intent path, so a failed one stays blocked
    /// and is not counted; derived rows are covered by the same closure.
    pub fn revoke_grant_ids(&mut self, ids: &[i64]) -> usize {
        let Some(archive) = self.archive.as_mut() else {
            return 0;
        };
        let mut revoked = 0;
        let mut seen = Vec::new();
        for id in ids {
            if seen.contains(id) {
                continue;
            }
            seen.push(*id);
            if archive.revoke_grant_with_intent(*id).unwrap_or(false) {
                revoked += 1;
            }
        }
        revoked
    }

    /// Revoke every archive grant a Trigger holds (used when it withdraws its
    /// own Read permission). Returns how many Read rows were removed; failures
    /// keep their durable intent / in-memory block and are not counted.
    pub fn revoke_reads_for(&mut self, holder: Handle) -> usize {
        let Some(archive) = self.archive.as_mut() else {
            return 0;
        };
        let holder = crate::harness::id(holder);
        let ids: Vec<i64> = archive
            .grants_of(&holder)
            .unwrap_or_default()
            .into_iter()
            .filter(|grant| grant.verb == Verb::Read)
            .map(|grant| grant.id)
            .collect();
        let mut revoked = 0;
        for id in ids {
            if archive.revoke_grant_with_intent(id).unwrap_or(false) {
                revoked += 1;
            }
        }
        revoked
    }

    /// Bounded read-your-writes barrier: wait at most `deadline` for every
    /// point committed through this host to become visible. Returns true
    /// when everything is visible (or nothing was pending). `false` means
    /// the deadline ran out or the writer stopped; callers must then treat
    /// fresh SQL queries as "not yet visible" instead of substituting an
    /// older value. Call this off the scheduler thread.
    ///
    /// At most one `archive-host-writes` waiter exists per host. A concurrent
    /// caller waits for that waiter's slot within its own deadline instead of
    /// spawning another thread, so timeouts never accumulate waiters.
    ///
    /// Caveat (documented in `docs/ARCHIVE-HOST.md` §10.2): the successful
    /// coverage record goes through `SqlSource::barrier`, which waits for
    /// everything enqueued before it. If another thread calls `commit` while
    /// this call is inside `barrier`, that later point is also waited for and
    /// the call can exceed `deadline`. The host's normal single waiting thread
    /// serializes `commit` and `await_writes`, where the bound is strict.
    pub fn await_writes(&self, deadline: Duration) -> bool {
        let Some(writer) = self.writer.as_ref() else {
            return false;
        };
        if self.sql.caught_up(writer) {
            return true;
        }
        if deadline.is_zero() {
            return false;
        }
        let end = Instant::now() + deadline;
        let (lock, cv) = &*self.wait_slot;
        let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while slot.busy {
            let now = Instant::now();
            if now >= end {
                return false;
            }
            slot = cv
                .wait_timeout(slot, end - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if self.sql.caught_up(writer) {
            return true;
        }
        slot.busy = true;
        drop(slot);
        let (tx, rx) = mpsc::channel();
        let waiter = Arc::clone(writer);
        let done = Arc::clone(&self.wait_slot);
        let spawned = thread::Builder::new()
            .name("archive-host-writes".into())
            .spawn(move || {
                let _done = WaitDone(done);
                let _ = tx.send(waiter.wait_visible());
            });
        if spawned.is_err() {
            self.wait_slot
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .busy = false;
            self.wait_slot.1.notify_all();
            return false;
        }
        let remaining = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            // The helper established visibility; record it for `caught_up`
            // and for `SqlSource::text_for_now`. Everything queued before
            // this point is already committed, so the barrier returns at once.
            Ok(Ok(_)) => {
                let ready = self.sql.barrier(writer);
                if ready {
                    self.prune_pending();
                }
                ready
            }
            _ => false,
        }
    }

    /// SQL text for one `sql` input block of `turn`.
    ///
    /// A `budget` of zero is the non-blocking host-thread path: it calls
    /// `SqlSource::text_for_now`, and a commit the writer still owes yields
    /// `SqlText::Failed("not yet visible")`, never an older value. A non-zero
    /// `budget` first takes the same non-blocking answer and, only when the
    /// sole obstacle is an uncommitted write, waits up to `budget` through
    /// `SqlSource::text_for_fresh` and reports "not yet visible" if the
    /// budget runs out.
    ///
    /// Every call with a wired writer appends a [`QueryWatermark`] record:
    /// `required` is the writer ticket watermark v captured before the query,
    /// `visible_tickets` / `visible_version` what was actually committed when
    /// the answer was decided. A successful (`Rows`/`Empty`) record always
    /// has `visible_tickets >= required` and `covered >= pending`.
    ///
    /// No archive yields `SqlText::NotWired("no archive is wired into this
    /// host")`; an unregistered Program, missing block or non-text Feed
    /// yields `SqlText::NotWired(reason)` from `SqlSource`; an unauthorized
    /// round yields `SqlText::Failed("not authorized")`; a failed query
    /// yields `SqlText::Failed("query failed: ...")`.
    pub fn query(&self, turn: &Turn, block: SqlBlock, budget: Duration) -> SqlText {
        let (Some(archive), Some(writer)) = (self.archive.as_ref(), self.writer.as_ref()) else {
            return SqlText::NotWired("no archive is wired into this host".into());
        };
        let required = writer.watermark().0;
        let now = self.sql.text_for_now(turn, block, archive, writer);
        let mut waited_us = 0u64;
        let text = if budget.is_zero() || now != SqlText::Failed("not yet visible".into()) {
            now
        } else {
            let started = Instant::now();
            let fresh = self
                .sql
                .text_for_fresh(turn, block, archive, writer, budget);
            waited_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            fresh
        };
        let (_, visible_tickets) = writer.watermark();
        let (pending, covered) = self.sql.progress(writer);
        let record = QueryWatermark {
            kind: "context",
            state: sql_text_state(&text),
            required,
            visible_tickets,
            covered,
            pending,
            visible_version: writer.visible(),
            waited_us,
        };
        debug_assert!(
            !record.succeeded() || record.reached(),
            "a successful SQL block answer must observe its required watermark: {record:?}"
        );
        self.record_query(record);
        text
    }

    /// Run one model-issued read-only SQL query as the round's principal.
    ///
    /// The query runs through `Archive::select_as`, so the archive ACL
    /// decides what it can see and field grants narrow the items. Rows are
    /// rendered with the same bounded format as `sql_source::SqlText`. A
    /// non-host caller that may read no node of a non-empty archive is
    /// `NotAuthorized`; a forbidden statement or hidden archive table is
    /// `NotAuthorized`; a SQL error is `QueryFailed`.
    ///
    /// A read that starts while a commit this host enqueued is still owed
    /// never answers from the older view: it returns
    /// `Ok(SqlText::Failed("not yet visible"))` (the explicit retry/timeout/
    /// failure state the host tool surface maps to `NotYetVisible` and the
    /// block surface renders as `[sql] failed: not yet visible`). Only a
    /// query decided after the writer watermark reached its required v may
    /// return `Rows` or `Empty`. Every call appends a [`QueryWatermark`].
    pub fn sql_query(&self, round: &RoundRef, query: &str, args: &[Value]) -> Result<SqlText, Error> {
        let (Some(archive), Some(writer)) = (self.archive.as_ref(), self.writer.as_ref()) else {
            self.record_query(QueryWatermark {
                kind: "tool",
                state: "NoArchive".into(),
                required: 0,
                visible_tickets: 0,
                covered: 0,
                pending: 0,
                visible_version: 0,
                waited_us: 0,
            });
            return Err(Error::NoArchive);
        };
        let required = writer.watermark().0;
        let started = Instant::now();
        let outcome: Result<SqlText, Error> = (|| {
            let who = self.principal(round).ok_or(Error::NotAuthorized)?;
            if query.is_empty() || query.len() > 8192 {
                return Err(Error::Rejected(
                    "the SQL query is empty or longer than 8192 bytes".into(),
                ));
            }
            if args.len() > 64 {
                return Err(Error::Rejected("too many SQL bindings (at most 64)".into()));
            }
            let mut owned: Vec<Cow<'_, str>> = Vec::with_capacity(args.len());
            for arg in args {
                let text = match arg {
                    Value::String(s) => Cow::Borrowed(s.as_str()),
                    Value::Number(n) => Cow::Owned(n.to_string()),
                    Value::Bool(b) => Cow::Borrowed(if *b { "1" } else { "0" }),
                    _ => {
                        return Err(Error::Rejected(
                            "SQL arguments must be strings, numbers or booleans".into(),
                        ));
                    }
                };
                owned.push(text);
            }
            let bindings: Vec<&str> = owned.iter().map(Cow::as_ref).collect();
            let all = archive
                .authorized(&Principal::host(), Verb::Read)
                .map_err(history_error)?;
            if !all.is_empty() && !who.is_host() {
                let readable = archive
                    .authorized(&who, Verb::Read)
                    .map_err(history_error)?;
                if readable.is_empty() {
                    return Err(Error::NotAuthorized);
                }
            }
            // Read-your-writes: the answer is only allowed to be a successful
            // view when every commit enqueued before this query is visible.
            // Otherwise the caller gets an explicit not-yet-visible outcome,
            // never rows from the previous snapshot.
            if !self.sql.caught_up(writer) {
                return Ok(SqlText::Failed("not yet visible".into()));
            }
            match archive.select_as(&who, query, &bindings) {
                Ok(rows) if rows.is_empty() => Ok(SqlText::Empty),
                Ok(rows) => {
                    let (text, truncated) = render_rows(&rows, self.sql.limits());
                    Ok(SqlText::Rows { text, truncated })
                }
                Err(history::Error::Denied) => Err(Error::NotAuthorized),
                Err(history::Error::Sql(error)) => {
                    let message = error.to_string();
                    if denied_surface(&message) {
                        Err(Error::NotAuthorized)
                    } else {
                        Err(Error::QueryFailed(message))
                    }
                }
                Err(history::Error::Limit) => Err(Error::Rejected("query budget exceeded".into())),
                Err(history::Error::Invalid) => Err(Error::Rejected("invalid query".into())),
                Err(other) => Err(history_error(other)),
            }
        })();
        let state = match &outcome {
            Ok(text) => sql_text_state(text),
            Err(Error::NotAuthorized) => "NotAuthorized".to_owned(),
            Err(Error::Rejected(_)) => "Rejected".to_owned(),
            Err(Error::QueryFailed(_)) => "QueryFailed".to_owned(),
            Err(Error::NoArchive) => "NoArchive".to_owned(),
            Err(Error::UnknownNode(_)) => "UnknownNode".to_owned(),
            Err(Error::NotWired(_)) => "NotWired".to_owned(),
        };
        let (_, visible_tickets) = writer.watermark();
        let (pending, covered) = self.sql.progress(writer);
        let record = QueryWatermark {
            kind: "tool",
            state,
            required,
            visible_tickets,
            covered,
            pending,
            visible_version: writer.visible(),
            waited_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(0),
        };
        debug_assert!(
            !record.succeeded() || record.reached(),
            "a successful SQL tool answer must observe its required watermark: {record:?}"
        );
        self.record_query(record);
        outcome
    }

    /// Apply a `Keep` / `Delete` / `Edit` intent to the round's checkpoint.
    ///
    /// The edit is authorized against `history`'s ACL before any content is
    /// read. A refusal returns an `Error` and leaves the archive, its grants
    /// and the event log untouched. On success a new immutable node is
    /// published (the source node and its branch are not modified), the
    /// Trigger's mapped head becomes the new node, one
    /// [`ArchiveEvent::Edited`] is recorded, and the outcome carries the
    /// complete prefix for the next round.
    pub fn edit(&mut self, round: &RoundRef, intent: &[EditOp]) -> Result<EditOutcome, Error> {
        self.edit_with_head_check(round, intent, false)
    }

    /// An in-flight model round can require its actual base to still be the
    /// mapped head. Direct callers can continue to edit an ancestor.
    pub(crate) fn edit_with_head_check(
        &mut self,
        round: &RoundRef,
        intent: &[EditOp],
        require_current: bool,
    ) -> Result<EditOutcome, Error> {
        if self.archive.is_none() {
            return Err(Error::NoArchive);
        }
        if intent.is_empty() {
            return Err(Error::Rejected(
                "an edit intent needs at least one Keep / Delete / Edit operation".into(),
            ));
        }
        let who = self.principal(round).ok_or(Error::NotAuthorized)?;
        // Authorize the principal before any stale-head/existence diagnostic:
        // a caller with no class/clearance/grant authority to edit anything
        // gets the same NotAuthorized regardless of node ids or head state.
        if !who.is_host() {
            let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
            if archive.authorized(&who, Verb::Edit).map_err(history_error)?.is_empty() {
                return Err(Error::NotAuthorized);
            }
        }
        // A Trigger edit is a compare-and-set on its mapped head. Two in-flight
        // rounds reading the same prefix therefore cannot both publish an edit:
        // the first moves the head, the second sees a stale source and is
        // refused before anything is written. A mapped pending point is not a
        // visible node yet; the host defers that round, and a direct caller gets
        // an explicit not-yet-visible refusal rather than "no checkpoint".
        let mapped = self
            .heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&round.trigger)
            .cloned();
        let mapped_node = match mapped {
            Some(Head::Node(node)) => Some(Some(node)),
            Some(Head::Pending(point)) => Some(self.stored_id(&point)),
            None => None,
        };
        if round.trigger.is_some() && matches!(mapped_node, Some(None)) {
            return Err(Error::Rejected(
                "stale edit: the mapped head is a pending commit from another concurrent round".into(),
            ));
        }
        let source = match round.node.or_else(|| mapped_node.flatten()) {
            Some(id) => id,
            None => {
                return Err(Error::Rejected(
                    "no visible checkpoint is mapped to this round".into(),
                ));
            }
        };
        if !who.is_host() {
            let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
            // Uniform denial before stale-head/node diagnostics: an unauthorized
            // caller (including one whose class/clearance or read grants fail)
            // learns nothing about node ids, heads or ancestor relationships.
            if !archive.may_edit(&who, source, round.into) {
                return Err(Error::NotAuthorized);
            }
        }
        // Falling back to the mapped node cannot prove that an unstamped
        // prefix was the one this model actually saw.
        if require_current && (round.node != Some(source) || mapped_node != Some(Some(source))) {
            return Err(Error::Rejected(
                "stale edit: the round prefix is not the exact current head".into(),
            ));
        }
        if round.trigger.is_some()
            && let Some(head) = mapped_node.flatten()
            && head != source
        {
            let archive = self.archive.as_ref().ok_or(Error::NoArchive)?;
            let reaches = archive
                .chain(head)
                .map_err(history_error)?
                .contains(&source);
            if !reaches {
                return Err(Error::Rejected(format!(
                    "stale edit: node {source} is not the current head {head} or an ancestor of it"
                )));
            }
        }
        let archive = self.archive.as_mut().expect("archive checked above");
        if who.is_host() {
            if archive.node(source).map_err(history_error)?.is_none() {
                return Err(Error::UnknownNode(source));
            }
            if let Some(target) = round.into
                && archive.node(target).map_err(history_error)?.is_none()
            {
                return Err(Error::UnknownNode(target));
            }
        } else {
            // A non-host caller is answered by the ACL before existence is
            // disclosed: a node it may not edit (existing or not) is simply
            // NotAuthorized, never UnknownNode. `authorized` reads only
            // grants and checkpoint ids, no item content.
            let editable = archive
                .authorized(&who, Verb::Edit)
                .map_err(history_error)?;
            if !editable.contains(&source) {
                return Err(Error::NotAuthorized);
            }
            if let Some(target) = round.into {
                let writable = archive
                    .authorized(&who, Verb::Write)
                    .map_err(history_error)?;
                if !writable.contains(&target) {
                    return Err(Error::NotAuthorized);
                }
            }
        }
        let previous_branch = branch_of(archive, source)?;
        let ops: Vec<history::Op> = intent
            .iter()
            .map(EditOp::to_history)
            .collect::<Result<_, _>>()?;
        // Authorization happens inside `edit_as` before the source is read.
        let node = archive
            .edit_as(&who, source, round.into, &ops)
            .map_err(history_error)?;
        let info = archive
            .node(node)
            .map_err(history_error)?
            .ok_or_else(|| Error::QueryFailed("the published edit node is missing".into()))?;
        let branch = match info.edited_into {
            Some(root) => root,
            None => archive
                .chain(node)
                .map_err(history_error)?
                .first()
                .copied()
                .unwrap_or(node),
        };
        // The outcome prefix is delivered to the editing principal; enforce
        // that principal's category/clearance/read view even though edit_as
        // already authorized the same source before publishing.
        let prefix = archive.load_for(&who, node).map_err(history_error)?;
        let prefix_items = prefix.items().count();
        let source_items = archive.load_for(&who, source).map_err(history_error)?.items().count();
        let actor = who.id().to_owned();
        self.heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(round.trigger, Head::Node(node));
        self.bump_head_version(round.trigger);
        self.bump_edit_epoch(round.trigger);
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ArchiveEvent::Edited {
                trigger: round.trigger,
                node,
                branch,
                source,
                actor: actor.clone(),
                prefix_items,
            });
        Ok(EditOutcome {
            node,
            branch,
            previous_branch,
            source,
            actor,
            prefix,
            prefix_items,
            source_items,
        })
    }

    /// Host-only sanitized projection helper: edit `source` into a new,
    /// independent, self-contained node with replacement markers from `ops`
    /// and category mask cleared to zero. The source and its bytes/labels are
    /// untouched; an audit row records the operation. A high-privilege
    /// non-host first uses [`ArchiveHost::edit`] and the host then calls
    /// [`ArchiveHost::label_content`] to lower that result explicitly.
    pub fn project(&mut self, source: i64, ops: &[history::Op]) -> Result<i64, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive
            .project_context(&Principal::host(), source, ops)
            .map_err(history_error)
    }

    /// Convenience host-only wrapper for item-aware public projection; the
    /// caller supplies the allowed category mask and redaction marker. The
    /// source node/bytes/labels stay untouched.
    pub fn project_visible(&mut self, source: i64, allowed: ContentClass, redaction_marker: &str) -> Result<i64, Error> {
        let archive = self.archive.as_mut().ok_or(Error::NoArchive)?;
        archive
            .project_visible(&Principal::host(), source, allowed, redaction_marker)
            .map_err(history_error)
    }

    /// Take the archive events recorded since the last call. At most
    /// [`EVENT_LOG_CAPACITY`] are retained; events displaced by newer ones are
    /// counted in [`ArchiveHost::dropped_events`].
    pub fn drain_events(&self) -> Vec<ArchiveEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// How many edit events have been evicted from the bounded
    /// [`EVENT_LOG_CAPACITY`]-entry log because the caller did not drain it
    /// before it overflowed. Cumulative for the lifetime of this host.
    pub fn dropped_events(&self) -> u64 {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped
    }

    /// Apply an edit outcome to the round that is still in flight.
    ///
    /// The in-flight `Turn` holds its own `Arc<Recipe>` snapshot, so
    /// `Kernel::retarget_prompt_from` (which updates the slot's recipe for
    /// future turns) does not change the prefix this round will commit from:
    /// `Kernel::commit_branch` reads `Turn.recipe.point`. This helper rewrites
    /// that point (and the node anchor) on the in-flight turn, exactly like
    /// the legacy browser host did at `browser.rs:922-924`. The round's
    /// eventual commit point then has `outcome.prefix` as its parent, so it
    /// attaches under the edit node instead of the old prefix.
    ///
    /// Call it in `host/intents.rs::apply_turn` on success, together with
    /// `Kernel::retarget_prompt_from(round.source, outcome.prefix.clone(),
    /// Some(outcome.node))` for the slot's future rounds. Returns
    /// `Rejected("the in-flight round carries no recipe")` for a turn that
    /// is not bound to a configuration prefix.
    pub fn rebase_turn(turn: &mut Turn, outcome: &EditOutcome) -> Result<(), Error> {
        let recipe = turn.recipe.as_mut().ok_or_else(|| {
            Error::Rejected("the in-flight round carries no recipe".into())
        })?;
        let recipe = Arc::make_mut(recipe);
        recipe.point = outcome.prefix.clone();
        recipe.anchor_node = Some(outcome.node);
        Ok(())
    }

    /// The prefix an in-flight turn currently commits from: its own recipe
    /// point, which `rebase_turn` and `retarget_prompt_from` can change.
    pub fn turn_prefix(turn: &Turn) -> Option<Arc<CachePoint>> {
        turn.recipe.as_ref().map(|recipe| recipe.point.clone())
    }

    /// Stop the writer and wait for its thread to finish. Any helper thread
    /// still finishing a barrier is waited for a bounded moment.
    pub fn close(mut self) -> Result<(), Error> {
        let outcome = Self::stop_writer(self.writer.take());
        drop(self.archive.take());
        drop(self.temp_files.take());
        outcome
    }

    /// Stop and join the writer. A failed writer is joined too (Writer::drop
    /// also joins when its last Arc is released), so its connection and the
    /// temporary-file guard are released before cleanup.
    fn stop_writer(mut shared: Option<Arc<Writer>>) -> Result<(), Error> {
        let Some(mut shared_writer) = shared.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Arc::try_unwrap(shared_writer) {
                Ok(writer) => return writer.finish().map(|_| ()).map_err(history_error),
                Err(still_shared) => {
                    if Instant::now() >= deadline {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(1));
                    shared_writer = still_shared;
                }
            }
        }
    }
}

impl Drop for ArchiveHost {
    fn drop(&mut self) {
        let _ = Self::stop_writer(self.writer.take());
        drop(self.archive.take());
        drop(self.temp_files.take());
    }
}

fn ring_wire(ring: Ring) -> &'static str { match ring { Ring::System => "system", Ring::Supervisor => "supervisor", Ring::Reactor => "reactor" } }
fn ring_from_wire(name: &str) -> Option<Ring> { match name { "system" => Some(Ring::System), "supervisor" => Some(Ring::Supervisor), "reactor" => Some(Ring::Reactor), _ => None } }

/// Branch root of an existing node; `UnknownNode` when the node is absent.
fn branch_of(archive: &Archive, node: i64) -> Result<i64, Error> {
    let info = archive
        .node(node)
        .map_err(history_error)?
        .ok_or(Error::UnknownNode(node))?;
    match info.edited_into {
        Some(root) => Ok(root),
        None => archive
            .chain(node)
            .map_err(history_error)?
            .first()
            .copied()
            .ok_or(Error::UnknownNode(node)),
    }
}

/// Tables the restricted query surface deliberately hides.
const HIDDEN_TABLES: [&str; 3] = ["archive", "payloads", "segments"];

/// The same wording as `sql_source` for a query refused by the restricted
/// surface, so neither layer leaks whether a hidden thing exists.
fn denied_surface(message: &str) -> bool {
    message.contains("not authorized")
        || message.contains("is prohibited")
        || message
            .strip_prefix("no such table: ")
            .is_some_and(|table| HIDDEN_TABLES.contains(&table.trim()))
}

/// The bounded rendering of `sql_source::SqlText::Rows`: one JSON array per
/// line under a header. Kept identical so a model-issued query and a `sql`
/// input block read the same way.
/// The precise state name a [`QueryWatermark`] records for an answer. The
/// four-state `SqlText::state()` lumps every failure into `Failed`; the
/// watermark names the retryable visibility state separately from a refusal
/// or a query error.
fn sql_text_state(text: &SqlText) -> String {
    match text {
        SqlText::Rows { .. } => "Rows".to_owned(),
        SqlText::Empty => "Empty".to_owned(),
        SqlText::NotWired(_) => "NotWired".to_owned(),
        SqlText::Failed(message) if message == "not yet visible" => "NotYetVisible".to_owned(),
        SqlText::Failed(message) if message == "not authorized" => "NotAuthorized".to_owned(),
        SqlText::Failed(message) if message == "query budget exceeded" || message == "invalid query" => {
            "Rejected".to_owned()
        }
        SqlText::Failed(_) => "QueryFailed".to_owned(),
    }
}

fn decimal_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

fn render_rows(rows: &[Vec<Value>], limits: TextLimits) -> (String, bool) {
    let total = rows.len();
    let longest_len = "[sql] rows:  of  (truncated)\n".len() + decimal_len(total) * 2;
    let budget = limits.max_bytes.saturating_sub(longest_len);
    let (body, shown, truncated) = render_bounded(rows, limits.max_rows, budget);
    let mut out = String::with_capacity(longest_len + body.len());
    if truncated {
        let _ = writeln!(out, "[sql] rows: {shown} of {total} (truncated)");
    } else {
        let _ = writeln!(out, "[sql] rows: {total}");
    }
    out.push_str(&body);
    (out, truncated)
}

fn render_bounded(rows: &[Vec<Value>], max_rows: usize, budget: usize) -> (String, usize, bool) {
    let mut body = String::new();
    let mut line_buf = Vec::new();
    let mut shown = 0;
    let mut truncated = false;
    for row in rows {
        if shown == max_rows {
            truncated = true;
            break;
        }
        line_buf.clear();
        let line = match serde_json::to_writer(&mut line_buf, row) {
            Ok(()) => std::str::from_utf8(&line_buf).unwrap_or("[]"),
            Err(_) => "[]",
        };
        let Some(room) = budget
            .checked_sub(body.len())
            .and_then(|left| left.checked_sub(1))
        else {
            truncated = true;
            break;
        };
        if line.len() <= room {
            body.push_str(line);
            body.push('\n');
            shown += 1;
            continue;
        }
        truncated = true;
        if room > 0 {
            let mut end = room.min(line.len());
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            body.push_str(&line[..end]);
            body.push('\n');
            shown += 1;
        }
        break;
    }
    (body, shown, truncated)
}

#[cfg(test)]
mod lineage_tests {
    use super::*;
    use crate::inference::Protocol;

    #[test]
    fn only_successful_roots_are_reused_and_collisions_recheck_the_node() {
        let mut host = ArchiveHost::ephemeral().unwrap();
        assert!(host.lineage_root(1).is_err());
        assert!(host.lineage_roots.is_empty());
        let point = CachePoint::committed(
            vec![serde_json::json!({"role":"system","content":"root"})],
            vec![],
            Protocol::Functions,
        ).unwrap();
        let id = host.save(None, &point).unwrap();
        assert_eq!(host.lineage_root(id).unwrap(), id);
        let slots = host.lineage_roots.len();
        assert!(slots > 0);
        assert!(host.lineage_root(id + slots as i64).is_err());
        assert_eq!(host.lineage_root(id).unwrap(), id);
        assert_eq!(host.lineage_roots.len(), slots);
    }

    #[test]
    fn new_host_archives_use_the_tuned_page_size_but_legacy_files_and_limited_fixtures_keep_theirs() {
        fn page_size(path: &str) -> i64 {
            rusqlite::Connection::open(path).unwrap().query_row("PRAGMA page_size", [], |row| row.get(0)).unwrap()
        }
        let ephemeral = ArchiveHost::ephemeral().unwrap();
        assert_eq!(page_size(ephemeral.location().unwrap()), crate::history::HOST_ARCHIVE_PAGE_SIZE_KIB * 1024);
        drop(ephemeral);
        // The page-capped SQLITE_FULL fixture keeps SQLite's default 4 KiB pages.
        let limited = ArchiveHost::ephemeral_limited(200).unwrap();
        assert_eq!(page_size(limited.location().unwrap()), 4096);
        drop(limited);

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("hyperreact-phase19-pagesize-{}-{stamp}.sqlite", std::process::id()));
        let name = path.to_string_lossy().into_owned();
        // A raw lower-level Archive keeps the old page size (callers that use limit_pages stay byte-compatible).
        drop(Archive::open(&path).unwrap());
        assert_eq!(page_size(&name), 4096);
        // Host::open on an existing file never rewrites its page size, and the archive still writes normally.
        let host = ArchiveHost::open(&path).unwrap();
        let point = CachePoint::committed(
            vec![serde_json::json!({"role":"assistant","content":"legacy-pages-ok"})],
            vec![], Protocol::Functions,
        ).unwrap();
        host.commit(None, point).unwrap();
        assert!(host.await_writes(std::time::Duration::from_secs(5)));
        assert_eq!(page_size(&name), 4096, "existing on-disk page size is retained");
        host.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{name}-wal"));
        let _ = std::fs::remove_file(format!("{name}-shm"));

        let fresh = std::env::temp_dir().join(format!("hyperreact-phase19-pagesize-new-{}-{stamp}.sqlite", std::process::id()));
        let fresh_name = fresh.to_string_lossy().into_owned();
        {
            let host = ArchiveHost::open(&fresh).unwrap();
            let point = CachePoint::committed(
                vec![serde_json::json!({"role":"assistant","content":"new-pages-ok"})],
                vec![], Protocol::Functions,
            ).unwrap();
            host.commit(None, point).unwrap();
            assert!(host.await_writes(std::time::Duration::from_secs(5)));
            assert_eq!(page_size(&fresh_name), crate::history::HOST_ARCHIVE_PAGE_SIZE_KIB * 1024);
            host.close().unwrap();
        }
        for path in [fresh_name.clone(), format!("{fresh_name}-wal"), format!("{fresh_name}-shm")] { let _ = std::fs::remove_file(path); }
    }
}
