//! SQL text production for `sql` input blocks, with deduplicated change
//! detection.
//!
//! One round plus one `sql` input block becomes bounded text whose first
//! words tell the four outcomes apart: rows, an empty result, a block that is
//! not wired to a registered Program, and a failed query. The query runs
//! through `Archive::select_as` under the identity of the round, so the
//! archive ACL decides what it can see; an unauthorized table or node yields
//! `Failed("not authorized")` and no content.
//!
//! Nothing here publishes to the signal bus or touches the kernel.
//! [`SqlSource::text_for_now`] never blocks, and the only thread the module
//! starts is one short-lived helper behind [`SqlSource::text_for_fresh`], at
//! most one at a time and never joined.

use crate::{
    Handle, Turn,
    contract::config::{BlockKind, TriggerConfig},
    history::{self, Archive, Principal, Verb, Writer, WriterQueue},
    prompt::{CAPTURE_FEED_ID_OFFSET, CachePoint, Feed, Kind, SIGNAL_FEED_ID_OFFSET},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

/// The one message of a failed query that tells an unauthorized caller apart.
const NOT_AUTHORIZED: &str = "not authorized";
/// The archive writer has not committed everything enqueued before the call.
const NOT_VISIBLE: &str = "not yet visible";
/// Longest query `Archive::select_as` accepts.
const MAX_QUERY_BYTES: usize = 8192;
/// Most bindings `Archive::select_as` accepts.
const MAX_BINDINGS: usize = 64;
/// Most nodes one Program may pin.
const MAX_NODES: usize = 4096;
/// Longest name a block source `sql:<name>` can carry (the contract caps the
/// whole source at 128 bytes).
const MAX_NAME_BYTES: usize = 124;
/// Ceiling of one bounded read-your-writes wait unless the source is
/// configured otherwise.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_millis(50);
/// Hard ceiling of one bounded wait, whatever the source is configured with.
pub const MAX_WAIT: Duration = Duration::from_secs(3600);
/// Reported results one subscription remembers by default.
pub const DEFAULT_MEMORY: usize = 256;
/// Subscriptions one detector remembers by default.
pub const DEFAULT_MAX_TRACKS: usize = 256;

/// Which of the four outcomes a text carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    Rows,
    Empty,
    NotWired,
    Failed,
}

/// What one SQL input block of one round produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlText {
    /// The query succeeded and returned rows. `text` is the bounded rendering
    /// of the rows, header included; `truncated` is set when a row or byte
    /// limit cut the result.
    Rows { text: String, truncated: bool },
    /// The query succeeded and returned no row.
    Empty,
    /// The block names no registered SQL Program, or its Feed is not the text
    /// Feed of an enabled `sql` block of this round. The string is the reason.
    NotWired(String),
    /// No result: the caller is not authorized, the query failed, or the
    /// archive has not caught up. The string is the message.
    Failed(String),
}

impl SqlText {
    pub fn state(&self) -> State {
        match self {
            Self::Rows { .. } => State::Rows,
            Self::Empty => State::Empty,
            Self::NotWired(_) => State::NotWired,
            Self::Failed(_) => State::Failed,
        }
    }

    /// Whether a row or byte limit cut the rows.
    pub fn truncated(&self) -> bool {
        matches!(self, Self::Rows { truncated: true, .. })
    }

    /// The text to inject. Every state starts with its own marker.
    pub fn text(&self) -> String {
        match self {
            Self::Rows { text, .. } => text.clone(),
            Self::Empty => "[sql] empty".to_owned(),
            Self::NotWired(reason) => format!("[sql] not-wired: {reason}"),
            Self::Failed(message) => format!("[sql] failed: {message}"),
        }
    }
}

/// Bounds of the rendered text. A host may tighten them, never loosen them
/// beyond [`TextLimits::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextLimits {
    /// Most rows rendered.
    pub max_rows: usize,
    /// Most bytes of the whole text, header and truncation marker included.
    pub max_bytes: usize,
}

impl TextLimits {
    /// The design maximum: what `Archive::select_as` itself can return.
    pub const MAX: Self = Self {
        max_rows: 512,
        max_bytes: 16 * 1024,
    };
    /// Smallest byte limit; the header always fits.
    pub const MIN_BYTES: usize = 256;

    fn clamped(self) -> Self {
        Self {
            max_rows: self.max_rows.clamp(1, Self::MAX.max_rows),
            max_bytes: self.max_bytes.clamp(Self::MIN_BYTES, Self::MAX.max_bytes),
        }
    }
}

impl Default for TextLimits {
    fn default() -> Self {
        Self {
            max_rows: 64,
            max_bytes: 4096,
        }
    }
}

/// Which archive nodes a Program is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeScope {
    /// Whatever the caller may read. A caller that may read no node of a
    /// non-empty archive is not authorized.
    Visible,
    /// Exactly these nodes. The caller must be allowed to read every one of
    /// them, or the query does not run.
    Nodes(Vec<i64>),
}

/// One named query of a [`SqlSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    query: String,
    bindings: Vec<String>,
    scope: NodeScope,
}

impl Program {
    /// A query over everything the caller may read.
    pub fn new(query: &str) -> Result<Self, Reject> {
        if query.is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(Reject::Query);
        }
        Ok(Self {
            query: query.to_owned(),
            bindings: Vec::new(),
            scope: NodeScope::Visible,
        })
    }

    /// Text bindings of the query, in `?1`, `?2`, ... order.
    pub fn with_bindings(mut self, bindings: &[&str]) -> Result<Self, Reject> {
        if bindings.len() > MAX_BINDINGS {
            return Err(Reject::Bindings);
        }
        self.bindings = bindings.iter().map(|b| (*b).to_owned()).collect();
        Ok(self)
    }

    /// Restrict the Program to the listed archive nodes.
    pub fn over_nodes(mut self, nodes: &[i64]) -> Result<Self, Reject> {
        if nodes.is_empty() || nodes.len() > MAX_NODES {
            return Err(Reject::Nodes);
        }
        self.scope = NodeScope::Nodes(nodes.to_vec());
        Ok(self)
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn bindings(&self) -> &[String] {
        &self.bindings
    }

    pub fn scope(&self) -> &NodeScope {
        &self.scope
    }
}

/// Why a Program or a name was refused. Nothing is recorded when one is returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// The name is not what a block source `sql:<name>` can carry.
    Name,
    /// The query is empty or longer than the archive accepts.
    Query,
    /// Too many bindings.
    Bindings,
    /// No node, or too many nodes.
    Nodes,
    /// The name is already registered.
    Duplicate,
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Name => "the name is not an identifier a sql:<name> source can carry",
            Self::Query => "the query is empty or too long",
            Self::Bindings => "too many bindings",
            Self::Nodes => "a Program pins between one and 4096 nodes",
            Self::Duplicate => "the name is already registered",
        })
    }
}

impl std::error::Error for Reject {}

/// One `sql` input block of the round being assembled: its position in
/// `input.blocks` and the text Feed the recipe asked the host to resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlBlock {
    pub position: u32,
    pub feed: Feed,
}

impl SqlBlock {
    /// The block a recipe Feed belongs to. A Feed that carries the signal bit
    /// or the capture bit does not address a block; production says so.
    pub fn of(feed: Feed) -> Self {
        Self {
            position: feed.id & !SIGNAL_FEED_ID_OFFSET,
            feed,
        }
    }
}

/// The identity a round runs its query as. `None` denies the round.
pub type Identity = Arc<dyn Fn(&Turn) -> Option<Principal> + Send + Sync>;

/// Named SQL Programs and the text they produce for `sql` input blocks.
pub struct SqlSource {
    programs: HashMap<String, Program>,
    identity: Identity,
    limits: TextLimits,
    max_wait: Duration,
    progress: Mutex<HashMap<WriterQueue, Progress>>,
    slot: Arc<(Mutex<Slot>, Condvar)>,
    started: AtomicU64,
}

/// What one archive writer still owes the source: points handed to it through
/// [`SqlSource::enqueue`] that no completed barrier has covered yet.
#[derive(Default, Clone, Copy)]
struct Progress {
    pending: u64,
    covered: u64,
}

/// Whether a barrier helper is running.
#[derive(Default)]
struct Slot {
    busy: bool,
}

impl SqlSource {
    /// A source with no Program. `identity` resolves the principal a round
    /// queries as; the host decides its clearance.
    pub fn new(identity: impl Fn(&Turn) -> Option<Principal> + Send + Sync + 'static) -> Self {
        Self::with_limits(identity, TextLimits::default())
    }

    pub fn with_limits(
        identity: impl Fn(&Turn) -> Option<Principal> + Send + Sync + 'static,
        limits: TextLimits,
    ) -> Self {
        Self::with_options(identity, limits, DEFAULT_MAX_WAIT)
    }

    /// `max_wait` is the ceiling of one [`SqlSource::text_for_fresh`] wait; it
    /// is itself capped at [`MAX_WAIT`].
    pub fn with_options(
        identity: impl Fn(&Turn) -> Option<Principal> + Send + Sync + 'static,
        limits: TextLimits,
        max_wait: Duration,
    ) -> Self {
        Self {
            programs: HashMap::new(),
            identity: Arc::new(identity),
            limits: limits.clamped(),
            max_wait: max_wait.min(MAX_WAIT),
            progress: Mutex::new(HashMap::new()),
            slot: Arc::new((Mutex::new(Slot::default()), Condvar::new())),
            started: AtomicU64::new(0),
        }
    }

    pub fn limits(&self) -> TextLimits {
        self.limits
    }

    pub fn max_wait(&self) -> Duration {
        self.max_wait
    }

    /// Register one Program under a name a block source `sql:<name>` can carry.
    pub fn register(&mut self, name: &str, program: Program) -> Result<(), Reject> {
        if name.is_empty()
            || name.len() > MAX_NAME_BYTES
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(Reject::Name);
        }
        if self.programs.contains_key(name) {
            return Err(Reject::Duplicate);
        }
        self.programs.insert(name.to_owned(), program);
        Ok(())
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        self.programs.remove(name).is_some()
    }

    pub fn program(&self, name: &str) -> Option<&Program> {
        self.programs.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.programs.keys().map(String::as_str)
    }

    /// Hand one commit to the archive writer. This is the commit path of a
    /// host whose rounds read their own writes: it is `Writer::enqueue` plus
    /// the bookkeeping that lets [`SqlSource::caught_up`] and
    /// [`SqlSource::text_for_now`] tell whether the writer still owes this
    /// source a commit. A point handed to the writer any other way is
    /// invisible to both.
    pub fn enqueue(
        &self,
        writer: &Writer,
        point: Arc<CachePoint>,
    ) -> Result<(), TrySendError<Arc<CachePoint>>> {
        writer.enqueue(point)?;
        self.note_enqueued(writer);
        Ok(())
    }

    /// Recovery-only waiting variant of [`SqlSource::enqueue`] for a
    /// replacement writer whose channel must keep its fixed bound.
    pub(crate) fn enqueue_wait(
        &self,
        writer: &Writer,
        point: Arc<CachePoint>,
    ) -> Result<(), Arc<CachePoint>> {
        writer.enqueue_wait(point)?;
        self.note_enqueued(writer);
        Ok(())
    }

    fn note_enqueued(&self, writer: &Writer) {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let queue = writer.queue();
        if let Some(entry) = progress.get_mut(queue) {
            entry.pending += 1;
        } else {
            // Replacing a stopped writer starts a fresh ticket sequence.
            // Drop retired queues when a new one first accepts a point.
            progress.retain(|owner, _| owner.is_live());
            progress.insert(
                queue.clone(),
                Progress {
                    pending: 1,
                    covered: 0,
                },
            );
        }
    }

    /// This source's bookkeeping against `writer`: `(pending, covered)` — the
    /// number of points enqueued through [`SqlSource::enqueue`] and how many
    /// of them a completed barrier has recorded as visible. A successful fresh
    /// query requires `covered >= pending`.
    pub fn progress(&self, writer: &Writer) -> (u64, u64) {
        let progress = self.progress_entry(writer.queue());
        (progress.pending, progress.covered)
    }
    /// Whether every point handed to `writer` through [`SqlSource::enqueue`]
    /// is committed. Never blocks and starts no thread.
    pub fn caught_up(&self, writer: &Writer) -> bool {
        let progress = self.progress_entry(writer.queue());
        progress.covered >= progress.pending
    }

    /// Block until every point handed to `writer` through
    /// [`SqlSource::enqueue`] is committed, then record that. For the host's
    /// own waiting queue: it waits as long as the writer needs, and `false`
    /// means the writer stopped first. Never call it on the scheduler thread.
    pub fn barrier(&self, writer: &Writer) -> bool {
        let key = writer.queue();
        let target = self.progress_entry(key).pending;
        match writer.wait_visible() {
            Ok(_) => {
                self.cover(key, target);
                true
            }
            Err(_) => false,
        }
    }

    /// Barrier helpers started so far. Zero-budget and non-blocking calls
    /// start none.
    pub fn barriers_started(&self) -> u64 {
        self.started.load(Ordering::Relaxed)
    }

    /// Whether a barrier helper is running.
    pub fn barrier_pending(&self) -> bool {
        self.slot.0.lock().unwrap_or_else(PoisonError::into_inner).busy
    }

    /// The text of `block` for `turn`, over what the archive connection sees
    /// right now. A commit the writer has not committed yet is simply absent;
    /// use [`SqlSource::text_for_now`] or [`SqlSource::text_for_fresh`] when
    /// the round must see it.
    pub fn text_for(&self, turn: &Turn, block: SqlBlock, archive: &Archive) -> SqlText {
        match self.ready(turn, block, archive) {
            Ok((program, who)) => self.query(program, &who, archive),
            Err(text) => text,
        }
    }

    /// The same text without ever blocking and without starting a thread: it
    /// is produced when every point handed to `writer` through
    /// [`SqlSource::enqueue`] is committed, and is `Failed("not yet visible")`
    /// otherwise. This is the entry for the scheduler thread; waiting for the
    /// writer is the host's own queue, which calls [`SqlSource::barrier`].
    pub fn text_for_now(
        &self,
        turn: &Turn,
        block: SqlBlock,
        archive: &Archive,
        writer: &Writer,
    ) -> SqlText {
        match self.ready(turn, block, archive) {
            Ok((program, who)) if self.caught_up(writer) => self.query(program, &who, archive),
            Ok(_) => SqlText::Failed(NOT_VISIBLE.to_owned()),
            Err(text) => text,
        }
    }

    /// The same text, but only once `writer` has committed every point
    /// handed to it through [`SqlSource::enqueue`]. The calling thread waits
    /// up to `budget`, capped at the configured [`SqlSource::max_wait`]
    /// ([`DEFAULT_MAX_WAIT`] unless configured) and never more than
    /// [`MAX_WAIT`]. A zero budget never waits and starts no thread. When the
    /// budget runs out, or the writer stopped first, the result is
    /// `Failed("not yet visible")`: an older value is never returned in its
    /// place.
    ///
    /// The wait runs on the calling thread, so call it off the scheduler
    /// thread. At most one helper thread per source waits on the writer at a
    /// time; a caller that finds it busy waits for it first. A helper left
    /// behind by a call that ran out of budget finishes on its own once the
    /// writer has drained or stopped; it holds one clone of the `Arc<Writer>`
    /// and is never joined, not even when the source is dropped.
    pub fn text_for_fresh(
        &self,
        turn: &Turn,
        block: SqlBlock,
        archive: &Archive,
        writer: &Arc<Writer>,
        budget: Duration,
    ) -> SqlText {
        match self.ready(turn, block, archive) {
            Ok((program, who)) if self.wait_bounded(writer, budget) => {
                self.query(program, &who, archive)
            }
            Ok(_) => SqlText::Failed(NOT_VISIBLE.to_owned()),
            Err(text) => text,
        }
    }

    /// Everything a query needs: the Program the block is wired to and an
    /// authorized identity. The writer is not consulted here, so a block that
    /// is not wired and an unauthorized round never wait for it.
    fn ready<'a>(
        &'a self,
        turn: &'a Turn,
        block: SqlBlock,
        archive: &Archive,
    ) -> Result<(&'a Program, Principal), SqlText> {
        let Some(config) = turn.config() else {
            return Err(not_wired("the round carries no configuration snapshot"));
        };
        let program = self.wired(config, block.position, block.feed)?;
        let Some(who) = (self.identity)(turn) else {
            return Err(SqlText::Failed(NOT_AUTHORIZED.to_owned()));
        };
        authorize(program, &who, archive)?;
        Ok((program, who))
    }

    fn query(&self, program: &Program, who: &Principal, archive: &Archive) -> SqlText {
        let bindings: Vec<&str> = program.bindings.iter().map(String::as_str).collect();
        run(program, &bindings, who, archive, self.limits)
    }

    fn produce(
        &self,
        config: &TriggerConfig,
        position: u32,
        feed: Feed,
        who: Option<&Principal>,
        archive: &Archive,
    ) -> SqlText {
        // Wiring is checked first: a block without a Program has no data
        // source, whoever asks.
        let program = match self.wired(config, position, feed) {
            Ok(program) => program,
            Err(text) => return text,
        };
        let Some(who) = who else {
            return SqlText::Failed(NOT_AUTHORIZED.to_owned());
        };
        if let Err(text) = authorize(program, who, archive) {
            return text;
        }
        self.query(program, who, archive)
    }

    /// The Program a block of `config` is wired to.
    fn wired(
        &self,
        config: &TriggerConfig,
        position: u32,
        feed: Feed,
    ) -> Result<&Program, SqlText> {
        if feed.kind != Kind::Text {
            return Err(not_wired(format!("feed {} is not a text Feed", feed.id)));
        }
        if feed.id & CAPTURE_FEED_ID_OFFSET != 0 {
            return Err(not_wired(format!(
                "feed {} belongs to a capture feed, not to a block",
                feed.id
            )));
        }
        let Some(spec) = config.input.blocks.get(position as usize) else {
            return Err(not_wired(format!(
                "input.blocks has no block at position {position}"
            )));
        };
        let signal = spec.source.as_deref() == Some("signal");
        let expected = if signal {
            position | SIGNAL_FEED_ID_OFFSET
        } else {
            position
        };
        if feed.id != expected {
            return Err(not_wired(format!(
                "feed {} is not the Feed of block {position}",
                feed.id
            )));
        }
        if spec.kind != BlockKind::Sql {
            return Err(not_wired(format!(
                "block {position} is a {} block, not a sql block",
                spec.kind
            )));
        }
        if !spec.enabled {
            return Err(not_wired(format!("block {position} is disabled")));
        }
        if signal {
            return Err(not_wired(format!(
                "block {position} reads the signal payload; the kernel resolves it"
            )));
        }
        let name = match spec.source.as_deref().and_then(|s| s.strip_prefix("sql:")) {
            Some(name)
                if !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                name
            }
            _ => {
                return Err(not_wired(format!(
                    "block {position} names no SQL Program"
                )));
            }
        };
        self.programs
            .get(name)
            .ok_or_else(|| not_wired(format!("no SQL Program named {name} is registered")))
    }

    fn progress_entry(&self, key: &WriterQueue) -> Progress {
        self.progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
            .unwrap_or_default()
    }

    /// A nonblocking barrier through an earlier sample. The caller binds
    /// pending and required to the same writer instance, in that order.
    /// Never mark later writes covered just because an older read is ready.
    pub(crate) fn cover_visible_prefix(&self, writer: &Writer, pending: u64, required: u64) -> bool {
        if writer.watermark().1 < required {
            return false;
        }
        self.cover(writer.queue(), pending);
        true
    }

    fn cover(&self, key: &WriterQueue, target: u64) {
        if let Some(progress) = self
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(key)
        {
            progress.covered = progress.covered.max(target);
        }
    }

    /// Wait on the calling thread, for at most `budget`, until `writer` has
    /// committed every point handed to it through [`SqlSource::enqueue`].
    /// The answer goes to this call alone; nothing is shared with other
    /// calls or other writers. `false` means the budget ran out, the writer
    /// stopped first, or no helper thread could be started.
    fn wait_bounded(&self, writer: &Arc<Writer>, budget: Duration) -> bool {
        let budget = budget.min(self.max_wait);
        if budget.is_zero() {
            return false;
        }
        let key = writer.queue();
        let deadline = Instant::now() + budget;
        let (lock, cv) = &*self.slot;
        let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while slot.busy {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            slot = cv
                .wait_timeout(slot, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        slot.busy = true;
        drop(slot);
        // Read before the helper starts: everything counted here was enqueued
        // before its barrier begins.
        let target = self.progress_entry(key).pending;
        let (tx, rx) = mpsc::channel();
        let (w, gate) = (Arc::clone(writer), Arc::clone(&self.slot));
        self.started.fetch_add(1, Ordering::Relaxed);
        let spawned = thread::Builder::new()
            .name("sql-source-barrier".to_owned())
            .spawn(move || {
                let _done = Done(gate);
                let _ = tx.send(w.wait_visible());
            });
        if spawned.is_err() {
            release(&self.slot);
            return false;
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(_)) => {
                self.cover(key, target);
                true
            }
            _ => false,
        }
    }
}

/// Frees the helper slot when a helper ends, whatever it did.
struct Done(Arc<(Mutex<Slot>, Condvar)>);

impl Drop for Done {
    fn drop(&mut self) {
        release(&self.0);
    }
}

fn release(gate: &Arc<(Mutex<Slot>, Condvar)>) {
    let (lock, cv) = &**gate;
    lock.lock().unwrap_or_else(PoisonError::into_inner).busy = false;
    cv.notify_all();
}

fn not_wired(reason: impl Into<String>) -> SqlText {
    SqlText::NotWired(reason.into())
}

/// Check the node scope of a Program against what the caller may read. The
/// query runs only when every node it is about is readable by the caller.
fn authorize(program: &Program, who: &Principal, archive: &Archive) -> Result<(), SqlText> {
    let all = archive
        .authorized(&Principal::host(), Verb::Read)
        .map_err(|e| SqlText::Failed(failure(&e)))?;
    if all.is_empty() {
        // Nothing is archived yet, so no node can be unauthorized.
        return Ok(());
    }
    let readable = if who.is_host() {
        all
    } else {
        drop(all);
        archive
            .authorized(who, Verb::Read)
            .map_err(|e| SqlText::Failed(failure(&e)))?
    };
    let denied = match &program.scope {
        NodeScope::Visible => readable.is_empty(),
        NodeScope::Nodes(nodes) => {
            if readable.is_empty() {
                true
            } else if nodes.len() <= 8 || readable.len() <= 32 {
                nodes.iter().any(|node| !readable.contains(node))
            } else {
                let set: HashSet<i64> = readable.into_iter().collect();
                nodes.iter().any(|node| !set.contains(node))
            }
        }
    };
    if denied {
        return Err(SqlText::Failed(NOT_AUTHORIZED.to_owned()));
    }
    Ok(())
}

fn run(
    program: &Program,
    bindings: &[&str],
    who: &Principal,
    archive: &Archive,
    limits: TextLimits,
) -> SqlText {
    match archive.select_as(who, &program.query, bindings) {
        Ok(rows) if rows.is_empty() => SqlText::Empty,
        Ok(rows) => {
            let (text, truncated) = render(&rows, limits);
            SqlText::Rows { text, truncated }
        }
        Err(e) => SqlText::Failed(failure(&e)),
    }
}

/// The message of a failed query. A table the restricted surface does not
/// expose, a statement it forbids, a denied node and a denied caller all read
/// the same, so that the message discloses nothing about what exists.
fn failure(e: &history::Error) -> String {
    match e {
        history::Error::Denied => NOT_AUTHORIZED.to_owned(),
        history::Error::Sql(e) => {
            let text = e.to_string();
            if denied(&text) {
                NOT_AUTHORIZED.to_owned()
            } else {
                format!("query failed: {text}")
            }
        }
        history::Error::Limit => "query budget exceeded".to_owned(),
        history::Error::Invalid => "invalid query".to_owned(),
        history::Error::Unavailable => "archive unavailable".to_owned(),
        other => format!("archive error: {other:?}"),
    }
}

/// Tables the archive keeps but the restricted query surface does not expose.
const HIDDEN_TABLES: [&str; 3] = ["archive", "payloads", "segments"];

/// Whether a SQLite message is the restricted surface refusing a query: a
/// statement or function it forbids, or a table of the archive it hides.
fn denied(message: &str) -> bool {
    message.contains("not authorized")
        || message.contains("is prohibited")
        || message
            .strip_prefix("no such table: ")
            .is_some_and(|table| HIDDEN_TABLES.contains(&table.trim()))
}

/// Render rows as one JSON array per line under a header that counts them.
/// The whole text stays within `limits.max_bytes`: rows beyond `max_rows` are
/// dropped, and the line that would cross the byte limit is cut at a character
/// boundary.
fn decimal_len(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn render(rows: &[Vec<Value>], limits: TextLimits) -> (String, bool) {
    use std::fmt::Write;

    let total = rows.len();
    let longest_len = "[sql] rows:  of  (truncated)\n".len() + 2 * decimal_len(total);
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

/// The rows as JSON lines, at most `max_rows` of them, within `budget` bytes
/// of body. Returns the body, the number of rows it shows and whether the
/// result was cut. A line that does not fit is cut at a character boundary
/// when at least one byte of it fits; a line with no room at all is not
/// written and not counted.
fn render_bounded(rows: &[Vec<Value>], max_rows: usize, budget: usize) -> (String, usize, bool) {
    let mut body = String::new();
    let mut shown = 0;
    let mut truncated = false;
    for row in rows {
        if shown == max_rows {
            truncated = true;
            break;
        }
        let line = serde_json::to_string(row).unwrap_or_else(|_| "[]".to_owned());
        // One byte of what is left ends the line.
        let Some(room) = budget
            .checked_sub(body.len())
            .and_then(|left| left.checked_sub(1))
        else {
            truncated = true;
            break;
        };
        if line.len() <= room {
            body.push_str(&line);
            body.push('\n');
            shown += 1;
            continue;
        }
        truncated = true;
        if room > 0 {
            body.push_str(&line[..floor_boundary(&line, room)]);
            body.push('\n');
            shown += 1;
        }
        break;
    }
    (body, shown, truncated)
}

/// The largest index at or below `room` that is a character boundary.
fn floor_boundary(line: &str, room: usize) -> usize {
    let mut end = room.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Identity of one result: its state and a digest of its rendered text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    state: State,
    len: u64,
    hash: u64,
}

impl Fingerprint {
    pub fn of(text: &SqlText) -> Self {
        let rendered = text.text();
        let mut hasher = DefaultHasher::new();
        text.state().hash(&mut hasher);
        rendered.hash(&mut hasher);
        Self {
            state: text.state(),
            len: rendered.len() as u64,
            hash: hasher.finish(),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }
    /// Stable digest of the result state and rendered text. Hosts include it
    /// in change-signal payloads as the deduplication summary.
    pub fn digest(&self) -> u64 {
        self.hash
    }
}

/// One subscriber of one SQL block: who reads it, and as whom.
#[derive(Debug, Clone)]
pub struct Subscription {
    /// The Trigger whose prompt carries the block.
    pub subscriber: Handle,
    /// Index of the block in `config.input.blocks`.
    pub position: u32,
    /// The configuration snapshot the block is read from.
    pub config: Arc<TriggerConfig>,
    /// The identity the query runs as.
    pub principal: Principal,
}

/// A result one subscription has not been shown before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub subscriber: Handle,
    pub position: u32,
    /// Host time of the poll that saw the result.
    pub at_us: u64,
    pub fingerprint: Fingerprint,
    pub text: SqlText,
}

/// What one subscription remembers: every result it has seen, and the
/// reported ones in report order.
#[derive(Default)]
struct Track {
    seen: HashSet<Fingerprint>,
    reported: VecDeque<Fingerprint>,
    last_polled: u64,
}

/// Polls SQL blocks and reports each new result once. It publishes nothing:
/// waking a Trigger from a [`Change`] is the host's job.
pub struct ChangeDetector {
    source: SqlSource,
    memory: usize,
    max_tracks: usize,
    tick: u64,
    tracks: HashMap<(Handle, u32), Track>,
}

impl ChangeDetector {
    pub fn new(source: SqlSource) -> Self {
        Self::with_memory(source, DEFAULT_MEMORY)
    }

    /// `memory` is the number of reported results one subscription
    /// remembers. Its baseline is never evicted; a reported result that has
    /// left that window is new again. `usize::MAX` remembers every result
    /// ever reported to a subscription.
    pub fn with_memory(source: SqlSource, memory: usize) -> Self {
        Self {
            source,
            memory: memory.max(1),
            max_tracks: DEFAULT_MAX_TRACKS,
            tick: 0,
            tracks: HashMap::new(),
        }
    }

    /// Also bound the number of subscriptions. When a new one arrives at the
    /// limit, the subscription that was polled longest ago is forgotten and
    /// starts over at its next result.
    pub fn with_track_limit(source: SqlSource, max_tracks: usize) -> Self {
        Self {
            max_tracks: max_tracks.max(1),
            ..Self::with_memory(source, DEFAULT_MEMORY)
        }
    }

    pub fn source(&self) -> &SqlSource {
        &self.source
    }

    /// The source itself, to register or drop Programs while the detector runs.
    pub fn source_mut(&mut self) -> &mut SqlSource {
        &mut self.source
    }

    /// Subscriptions with a remembered result.
    pub fn tracked(&self) -> usize {
        self.tracks.len()
    }

    /// Forget one subscription. The next poll treats its result as a baseline.
    pub fn forget(&mut self, subscriber: Handle, position: u32) -> bool {
        self.tracks.remove(&(subscriber, position)).is_some()
    }

    /// Forget every subscription of one subscriber after its read grant is
    /// withdrawn. The next poll records the restricted view as the new
    /// baseline instead of reporting the loss of data as a change signal.
    pub fn forget_subscriber(&mut self, subscriber: Handle) {
        self.tracks.retain(|(holder, _), _| *holder != subscriber);
    }

    /// Evaluate every subscription against what the archive holds now and
    /// return the results that are new to their subscriber.
    ///
    /// The first result a subscription is seen with is its baseline: it is
    /// remembered and not reported. After that a result is reported once,
    /// the first time the subscription sees it, and a result it still
    /// remembers is not reported again, whether it comes back after a change
    /// or after the value went back to an earlier one; the same text is not a
    /// change. Several commits between two polls therefore merge into at most
    /// one report, of the latest result. A subscription that appears twice in
    /// one batch is polled once.
    pub fn poll(
        &mut self,
        subscriptions: &[Subscription],
        archive: &Archive,
        now: u64,
    ) -> Vec<Change> {
        if subscriptions.is_empty() {
            return Vec::new();
        }
        let mut changes = Vec::new();
        let mut polled = (subscriptions.len() > 16).then(|| HashSet::with_capacity(subscriptions.len()));
        for (idx, sub) in subscriptions.iter().enumerate() {
            let key = (sub.subscriber, sub.position);
            if let Some(seen) = polled.as_mut() {
                if !seen.insert(key) {
                    continue;
                }
            } else if subscriptions[..idx]
                .iter()
                .any(|prev| (prev.subscriber, prev.position) == key)
            {
                continue;
            }
            if !self.tracks.contains_key(&key) && self.tracks.len() >= self.max_tracks {
                self.evict_longest_unpolled();
            }
            self.tick += 1;
            let tick = self.tick;
            let feed = feed_of(&sub.config, sub.position);
            let text = self.source.produce(
                &sub.config,
                sub.position,
                feed,
                Some(&sub.principal),
                archive,
            );
            let fingerprint = Fingerprint::of(&text);
            let track = self.tracks.entry(key).or_default();
            track.last_polled = tick;
            if track.seen.contains(&fingerprint) {
                continue;
            }
            let baseline = track.seen.is_empty();
            track.seen.insert(fingerprint);
            if !baseline {
                track.reported.push_back(fingerprint);
                if track.reported.len() > self.memory
                    && let Some(oldest) = track.reported.pop_front()
                {
                    track.seen.remove(&oldest);
                }
                changes.push(Change {
                    subscriber: sub.subscriber,
                    position: sub.position,
                    at_us: now,
                    fingerprint,
                    text,
                });
            }
        }
        changes
    }

    fn evict_longest_unpolled(&mut self) {
        let oldest = self
            .tracks
            .iter()
            .min_by_key(|(_, track)| track.last_polled)
            .map(|(key, _)| *key);
        if let Some(key) = oldest {
            self.tracks.remove(&key);
        }
    }
}

/// The text Feed the kernel binds for the block at `position`.
fn feed_of(config: &TriggerConfig, position: u32) -> Feed {
    let spec = config.input.blocks.get(position as usize);
    let signal = spec.is_some_and(|spec| spec.source.as_deref() == Some("signal"));
    Feed {
        id: if signal {
            position | SIGNAL_FEED_ID_OFFSET
        } else {
            position
        },
        kind: Kind::Text,
        pre_roll_us: spec.map_or(0, |spec| spec.preroll_ms.saturating_mul(1000)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(value: &str) -> Vec<Value> {
        vec![json!(value)]
    }

    #[test]
    fn a_body_budget_of_zero_renders_no_row() {
        assert_eq!(render_bounded(&[row("a")], 4, 0), (String::new(), 0, true));
        assert_eq!(render_bounded(&[], 4, 0), (String::new(), 0, false));
    }

    #[test]
    fn a_budget_below_one_line_cuts_that_line() {
        // `["a"]` is five bytes, six with its newline: two bytes fit.
        assert_eq!(render_bounded(&[row("a")], 4, 3), ("[\"\n".to_owned(), 1, true));
        assert_eq!(render_bounded(&[row("a")], 4, 5), ("[\"a\"\n".to_owned(), 1, true));
    }

    #[test]
    fn a_budget_of_exactly_one_line_takes_that_line_and_nothing_more() {
        assert_eq!(
            render_bounded(&[row("a")], 4, 6),
            ("[\"a\"]\n".to_owned(), 1, false)
        );
        // The body is full; the next row, short or long, has no room at all.
        // It is not written and not counted.
        for next in ["b", "bbbbbbbbbbbbbbbb"] {
            assert_eq!(
                render_bounded(&[row("a"), row(next)], 4, 6),
                ("[\"a\"]\n".to_owned(), 1, true)
            );
        }
    }

    #[test]
    fn a_cut_line_never_splits_a_character() {
        // `["ééé"]` is ten bytes; five bytes fit before the newline, which is
        // one whole `é` and half of the next.
        assert_eq!(
            render_bounded(&[row("ééé")], 4, 6),
            ("[\"é\n".to_owned(), 1, true)
        );
    }

    #[test]
    fn the_row_limit_cuts_without_a_byte_limit() {
        let rows = [row("a"), row("b"), row("c")];
        assert_eq!(
            render_bounded(&rows, 2, usize::MAX),
            ("[\"a\"]\n[\"b\"]\n".to_owned(), 2, true)
        );
        assert_eq!(
            render_bounded(&rows, 3, usize::MAX),
            ("[\"a\"]\n[\"b\"]\n[\"c\"]\n".to_owned(), 3, false)
        );
    }

    #[test]
    fn the_whole_text_stays_within_the_byte_limit() {
        let rows: Vec<Vec<Value>> = (0..40)
            .map(|i| row(&"x".repeat(if i % 3 == 0 { 400 } else { 7 })))
            .collect();
        for max_bytes in [TextLimits::MIN_BYTES, 257, 300, 1000, 4096] {
            let limits = TextLimits {
                max_rows: 64,
                max_bytes,
            };
            let (text, truncated) = render(&rows, limits);
            assert!(text.len() <= max_bytes, "{} > {max_bytes}", text.len());
            assert!(truncated);
            assert!(text.starts_with("[sql] rows: "));
            assert!(!text.ends_with("\n\n"), "an empty line was written");
        }
        let (text, truncated) = render(&[row("a")], TextLimits::default());
        assert_eq!((text.as_str(), truncated), ("[sql] rows: 1\n[\"a\"]\n", false));
    }
}
