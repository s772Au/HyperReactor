//! Immutable checkpoint archive. Use off the scheduler thread. The host owns
//! authorization; only expose scoped SELECT to untrusted readers.
mod grant_batch;

use crate::{Ring, field_acl::FieldAccess, prompt::CachePoint};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Json(serde_json::Error),
    /// A filesystem failure outside SQLite (for example the durable
    /// revocation journal sidecar could not be written or sync'ed).
    Io(std::io::Error),
    Invalid,
    Protected,
    Unpaired,
    Limit,
    /// No grant covers the requested node, branch or field for this caller.
    Denied,
    /// The background writer stopped before the requested version was visible.
    Unavailable,
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// Consume original units in order. Unspecified tail is retained.
#[derive(Debug, Serialize, Deserialize)]
pub enum Op {
    Keep(usize),
    Delete(usize),
    Edit(usize, String),
}
fn splice<T: Clone>(src: &[T], ops: &[Op], replacement: impl Fn(&str) -> Vec<T>) -> Result<Vec<T>> {
    let mut rest = src;
    let mut out = Vec::new();
    for op in ops {
        let &n = match op {
            Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => n,
        };
        if n == 0 || n > rest.len() {
            return Err(Error::Invalid);
        }
        let (part, tail) = rest.split_at(n);
        match op {
            Op::Keep(_) => out.extend_from_slice(part),
            Op::Delete(_) => {}
            Op::Edit(_, text) => out.extend(replacement(text)),
        }
        rest = tail
    }
    out.extend_from_slice(rest);
    Ok(out)
}
fn advance_chars(s: &str, n: usize) -> Result<(&str, &str)> {
    if n == 0 {
        return Err(Error::Invalid);
    }
    if s.is_ascii() {
        if n > s.len() {
            return Err(Error::Invalid);
        }
        return Ok(s.split_at(n));
    }
    let mut chars = s.chars();
    for _ in 0..n {
        chars.next().ok_or(Error::Invalid)?;
    }
    let split = s.len() - chars.as_str().len();
    Ok(s.split_at(split))
}

pub fn edit_text(text: &str, ops: &[Op]) -> Result<String> {
    if ops.is_empty() {
        return Ok(text.to_owned());
    }
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    for op in ops {
        let &n = match op {
            Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => n,
        };
        let (part, tail) = advance_chars(rest, n)?;
        match op {
            Op::Keep(_) => out.push_str(part),
            Op::Delete(_) => {}
            Op::Edit(_, replacement) => out.push_str(replacement),
        }
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}
/// The union of explicit item labels on a node view. Missing rows mean zero.
/// PHASE49: bump the single durable item-label revision once inside the
/// caller's IMMEDIATE transaction. Every archive mutation that can change the
/// checkpoint evidence (label_item, label_content, publish, save_batch) calls
/// this exactly once before commit; a failed transaction rolls the bump back.
fn bump_item_label_revision(db: &Connection) -> Result<()> {
    let changed = db.execute("UPDATE item_label_revision SET revision=revision+1 WHERE id=1", [])?;
    if changed != 1 { return Err(Error::Invalid); }
    Ok(())
}

fn item_label_union(db: &Connection, node: i64) -> Result<i64> {
    let mut stmt = db.prepare_cached("SELECT content_classes FROM item_content_labels WHERE node=?")?;
    let mut rows = stmt.query([node])?;
    let mut union = 0i64;
    while let Some(row) = rows.next()? {
        union |= row.get::<_, i64>(0)?;
    }
    Ok(union)
}
/// Compute inherited labels for item-level `Keep`/`Delete`/`Edit`. Kept items
/// keep their label; a replacement inherits the union of every original item
/// it consumed (so editing text or deleting the visible part cannot wash it).
fn splice_item_labels(src: &[ContentClass], ops: &[Op]) -> Result<Vec<ContentClass>> {
    let mut rest = src;
    let mut out = Vec::new();
    for op in ops {
        let n = match op { Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => *n };
        if n == 0 || n > rest.len() { return Err(Error::Invalid); }
        let (part, tail) = rest.split_at(n);
        match op {
            Op::Keep(_) => out.extend_from_slice(part),
            Op::Delete(_) => {}
            Op::Edit(_, _) => {
                let mut union = ContentClass::NONE;
                for label in part { union = union | *label; }
                out.push(union);
            }
        }
        rest = tail;
    }
    out.extend_from_slice(rest);
    Ok(out)
}

pub use crate::content_class::ContentClass;

/// Caller identity supplied by the trusted host. The ring is an audit label
/// only: it never grants or denies access to archived data. `clearance` is
/// the highest node clearance the caller may reach, independent of the ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    id: String,
    ring: Ring,
    clearance: u8,
    allowed_classes: ContentClass,
    host: bool,
}
impl Principal {
    /// The trusted host. Every entry point without an explicit caller acts
    /// as this identity and is not subject to grants.
    pub fn host() -> Self {
        Self {
            id: "host".into(),
            ring: Ring::System,
            clearance: u8::MAX,
            allowed_classes: ContentClass::ALL,
            host: true,
        }
    }
    /// `None` for an empty id or the reserved host id.
    pub fn new(id: impl Into<String>, ring: Ring, clearance: u8) -> Option<Self> {
        let id = id.into();
        (!id.is_empty() && id != "host").then_some(Self {
            id,
            ring,
            clearance,
            allowed_classes: ContentClass::NONE,
            host: false,
        })
    }
    /// Add content-category clearance to this principal. `Principal::new`
    /// starts with none, so all existing callers retain their exact access.
    pub fn with_allowed_classes(mut self, classes: ContentClass) -> Self {
        self.allowed_classes = classes;
        self
    }
    /// Alias used by embedders that call the mask by its longer name.
    pub fn with_classes(self, classes: ContentClass) -> Self {
        self.with_allowed_classes(classes)
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn ring(&self) -> Ring {
        self.ring
    }
    pub fn clearance(&self) -> u8 {
        self.clearance
    }
    pub fn allowed_classes(&self) -> ContentClass {
        self.allowed_classes
    }
    pub fn is_host(&self) -> bool {
        self.host
    }
}

/// Read exposes a node to scoped queries and to edits as source material.
/// Edit publishes a new version of one node. Write files a cross-branch edit
/// into a branch. Verbs never imply each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verb {
    Read,
    Edit,
    Write,
}
impl Verb {
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Write => "write",
        }
    }
}

/// `Node` covers exactly one checkpoint. `Branch` covers every checkpoint
/// reached from the stored branch root by `parent` children and `edited_into`
/// edits, recursively (the `cover` closure); a node may be covered by several
/// branch grants, for example its lineage root and the root of an enclosing
/// edit branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Node,
    Branch,
}
impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Branch => "branch",
        }
    }
}

/// One authorization record. `node` is the checkpoint for `Node` and the
/// branch root for `Branch`. `fields=None` exposes every field; any
/// `Some(FieldAccess)` is a typed read-only restriction: legacy v1 literal
/// top-level keys or v2 nested field paths. `Some` is never full for gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub id: i64,
    pub holder: String,
    pub verb: Verb,
    pub scope: Scope,
    pub node: i64,
    pub fields: Option<FieldAccess>,
    pub issuer: String,
    pub derived_from: Option<i64>,
    pub at: i64,
}
type GrantRow = (
    i64,
    String,
    String,
    String,
    i64,
    Option<String>,
    String,
    Option<i64>,
    i64,
);
fn decode_grant(r: GrantRow) -> Result<Grant> {
    Ok(Grant {
        id: r.0,
        holder: r.1,
        verb: match r.2.as_str() {
            "read" => Verb::Read,
            "edit" => Verb::Edit,
            _ => Verb::Write,
        },
        scope: match r.3.as_str() {
            "node" => Scope::Node,
            _ => Scope::Branch,
        },
        node: r.4,
        fields: r.5.map(|s| FieldAccess::decode_stored(&s).map_err(|_| Error::Invalid)).transpose()?,
        issuer: r.6,
        derived_from: r.7,
        at: r.8,
    })
}

fn grant_row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<GrantRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

/// Host-injected wall clock in microseconds since the Unix epoch (invariant
/// I5). It stamps the edit index and the grants, never the scheduler.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
fn wall_clock() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .unwrap_or(i64::MAX)
}

const SCHEMA: &str = r#"
PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS archive(key BLOB NOT NULL);
INSERT INTO archive SELECT randomblob(16) WHERE NOT EXISTS(SELECT 1 FROM archive);
CREATE TABLE IF NOT EXISTS payloads(id INTEGER PRIMARY KEY,bucket INTEGER NOT NULL,body TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS buckets ON payloads(bucket);
CREATE TABLE IF NOT EXISTS checkpoints(
 id INTEGER PRIMARY KEY,
 parent INTEGER REFERENCES checkpoints,
 edited_from INTEGER REFERENCES checkpoints,
 edited_into INTEGER REFERENCES checkpoints,
 catalog INTEGER NOT NULL REFERENCES payloads,
 run TEXT, trigger_id TEXT, turn_no INTEGER, ring INTEGER,
 creator TEXT, clearance INTEGER NOT NULL DEFAULT 0,
 content_classes INTEGER NOT NULL DEFAULT 0,
 item_labeled INTEGER NOT NULL DEFAULT 0,
 created INTEGER NOT NULL DEFAULT(unixepoch()),
 CHECK(parent IS NULL OR edited_from IS NULL)
);
CREATE INDEX IF NOT EXISTS branches ON checkpoints(parent);
CREATE INDEX IF NOT EXISTS edits ON checkpoints(edited_from);
CREATE INDEX IF NOT EXISTS origins ON checkpoints(run,trigger_id,turn_no);
CREATE TABLE IF NOT EXISTS segments(
 cp INTEGER REFERENCES checkpoints, pos INTEGER, payload INTEGER NOT NULL REFERENCES payloads,
 PRIMARY KEY(cp,pos)) WITHOUT ROWID;
CREATE VIEW IF NOT EXISTS items AS SELECT cp,pos,body FROM segments JOIN payloads ON payloads.id=segments.payload;
CREATE TABLE IF NOT EXISTS grants(
 id INTEGER PRIMARY KEY,
 holder TEXT NOT NULL, verb TEXT NOT NULL, scope TEXT NOT NULL,
 node INTEGER NOT NULL REFERENCES checkpoints,
 fields TEXT, issuer TEXT NOT NULL, derived_from INTEGER REFERENCES grants,
 at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS grants_holder ON grants(holder);
CREATE INDEX IF NOT EXISTS grants_node ON grants(node);
CREATE INDEX IF NOT EXISTS grants_derived ON grants(derived_from);
-- Durable revocation intents. A host writes one row before attempting the
-- DELETE of a grant (and its derived descendants); the row is removed in
-- the same transaction only when that DELETE succeeds. If the DELETE fails
-- (forced trigger, lock, disk error) the intent is committed on its own,
-- so a crash or a restart still knows the grant must stay fail-closed and
-- must be reclaimed before it can authorize anything again. The grant
-- columns are a fingerprint of the row that was revoked: SQLite may reuse
-- an integer primary key after a delete, and a new grant that happens to
-- get the same id must never be mistaken for the revoked one.
CREATE TABLE IF NOT EXISTS grant_revocations(
 grant_id INTEGER PRIMARY KEY,
 holder TEXT NOT NULL, verb TEXT NOT NULL, scope TEXT NOT NULL,
 node INTEGER NOT NULL, fields TEXT, at INTEGER NOT NULL,
 root INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS edit_index(
 id INTEGER PRIMARY KEY,
 node INTEGER NOT NULL REFERENCES checkpoints,
 source INTEGER NOT NULL REFERENCES checkpoints,
 target INTEGER NOT NULL REFERENCES checkpoints,
 kind TEXT NOT NULL, pos INTEGER, part INTEGER, ops TEXT NOT NULL,
 actor TEXT NOT NULL, authority TEXT NOT NULL,
 edit_grant INTEGER, read_grant INTEGER, write_grant INTEGER,
 at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS edit_node ON edit_index(node);
CREATE INDEX IF NOT EXISTS edit_actor ON edit_index(actor);
CREATE INDEX IF NOT EXISTS edit_at ON edit_index(at);
CREATE TABLE IF NOT EXISTS content_label_audit(
 id INTEGER PRIMARY KEY,
 node INTEGER NOT NULL REFERENCES checkpoints,
 before_mask INTEGER NOT NULL,
 added_mask INTEGER NOT NULL,
 removed_mask INTEGER NOT NULL,
 after_mask INTEGER NOT NULL,
 actor TEXT NOT NULL,
 kind TEXT NOT NULL,
 at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS content_label_audit_node ON content_label_audit(node);
-- P05 item-level first slice (additive, host-only): explicit category labels on
-- logical item positions of a leaf checkpoint view, with monotonic node-union
-- propagation and an audit row per host change. Old binaries ignore these
-- tables; rollback keeps the node-level content_classes union intact.
CREATE TABLE IF NOT EXISTS item_content_labels(
 node INTEGER NOT NULL REFERENCES checkpoints,
 pos INTEGER NOT NULL,
 content_classes INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(node,pos)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS item_content_label_audit(
 id INTEGER PRIMARY KEY,
 node INTEGER NOT NULL REFERENCES checkpoints,
 pos INTEGER NOT NULL,
 before_mask INTEGER NOT NULL,
 added_mask INTEGER NOT NULL,
 removed_mask INTEGER NOT NULL,
 after_mask INTEGER NOT NULL,
 actor TEXT NOT NULL,
 kind TEXT NOT NULL,
 at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS item_content_label_audit_node ON item_content_label_audit(node);
-- PHASE49: a single durable monotonic revision, bumped once per metadata-
-- changing transaction. Initialized to zero when upgraded from an archive
-- without this table; checkpoint evidence uses it to accept newer archive
-- state while still detecting older-archive rollback and same-revision tamper.
CREATE TABLE IF NOT EXISTS item_label_revision(
 id INTEGER PRIMARY KEY CHECK(id=1),
 revision INTEGER NOT NULL
);
INSERT OR IGNORE INTO item_label_revision(id,revision) VALUES(1,0);
"#;

/// Add the label columns to an archive written before they existed. Existing
/// rows keep `creator` NULL (host-owned) and clearance 0.
fn migrate(db: &Connection) -> Result<()> {
    let mut columns = HashSet::new();
    let mut stmt = db.prepare("PRAGMA table_info(checkpoints)")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        columns.insert(r.get::<_, String>(1)?);
    }
    for (name, decl) in [
        ("creator", "TEXT"),
        ("clearance", "INTEGER NOT NULL DEFAULT 0"),
        ("content_classes", "INTEGER NOT NULL DEFAULT 0"),
        ("item_labeled", "INTEGER NOT NULL DEFAULT 0"),
        ("edited_into", "INTEGER REFERENCES checkpoints"),
    ] {
        if !columns.contains(name) {
            db.execute_batch(&format!("ALTER TABLE checkpoints ADD COLUMN {name} {decl}"))?;
        }
    }
    // Older durable files have grant_revocations without the root flag. All
    // existing rows were roots written by the previous root-only revoke.
    let mut revocation_columns = HashSet::new();
    let mut stmt = db.prepare("PRAGMA table_info(grant_revocations)")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        revocation_columns.insert(r.get::<_, String>(1)?);
    }
    drop(rows);
    drop(stmt);
    if !revocation_columns.contains("root") {
        db.execute_batch("ALTER TABLE grant_revocations ADD COLUMN root INTEGER NOT NULL DEFAULT 1")?;
    }
    Ok(())
}

pub struct Archive {
    db: Connection,
    // All reader connections mounted by one ArchiveHost share failed
    // revocations. The normal read path never takes a mutex.
    pending_reads: Arc<PendingReads>,
    key: [u8; 16],
    session: String,
    clock: Clock,
    /// Sidecar intent journal next to the database file (`<path>.revocations`).
    /// It is written and fsync'ed before any main-database write, so a busy
    /// main database cannot prevent the revocation intent from being durable.
    /// `None` only for a pure `:memory:` database with no durable path.
    journal: Option<PathBuf>,
    /// Lock for this archive's sidecar journal. Locks are shared by equivalent
    /// paths, so concurrent writers for one archive still serialize their
    /// read/merge/replace sequence while unrelated archives proceed in
    /// parallel.
    journal_lock: Option<JournalLockLease>,
    /// Optional owner guard for a host-private temporary database. Every
    /// connection (reader, writer thread, Harness) holds the same guard; the
    /// files are removed only after the last connection and the host drop.
    _cleanup: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// Bounded MRU memo (`ENCODE_MEMO_CAPACITY` entries) of recently committed
    /// serialized payloads, held as the exact parsed Values they were serialized
    /// from. payloads is append-only; only ids from a successful COMMIT enter
    /// here, and `serialization_exact` proves the same JSON text and row id as
    /// the bucket+body lookup before any reuse. A failed save_batch drops its
    /// transaction-local working copy, so the previously committed entries stay
    /// intact.
    encode_memo: EncodeMemo,
}

#[derive(Default)]
struct PendingReads(OnceLock<Mutex<HashMap<i64, String>>>);

impl PendingReads {
    /// Grant ids whose revocation was recorded (durably or for this host)
    /// but whose row has not been reclaimed yet. Only the exact revoked
    /// rows lose access: another live grant of the same holder, for another
    /// branch or source, stays effective.
    fn ids(&self) -> HashSet<i64> {
        self.0
            .get()
            .map(|pending| {
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .keys()
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }
    fn forget(&self, grant_id: i64) -> bool {
        self.0.get().is_some_and(|pending| {
            pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&grant_id)
                .is_some()
        })
    }
}


/// Sidecar suffix appended to the database path. The journal is deliberately
/// a separate file: it can be atomically replaced and fsync'ed even while the
/// main SQLite database is locked by another connection's BEGIN IMMEDIATE.
pub(crate) const REVOCATION_JOURNAL_SUFFIX: &str = ".revocations";
const REVOCATION_JOURNAL_VERSION: u32 = 1;
const REVOCATION_JOURNAL_MAX_ENTRIES: usize = 4096;
const REVOCATION_JOURNAL_MAX_BYTES: usize = 4 * 1024 * 1024;
static REVOCATION_JOURNAL_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>>
    = OnceLock::new();
static REVOCATION_JOURNAL_TMP: AtomicU64 = AtomicU64::new(0);

struct JournalLockLease {
    key: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl JournalLockLease {
    fn mutex(&self) -> &Mutex<()> {
        &self.lock
    }
}

impl Drop for JournalLockLease {
    fn drop(&mut self) {
        // Take the registry lock before deciding whether this is the last
        // lease. A lookup can upgrade the Weak reference concurrently, so an
        // unlocked strong-count check could remove a lock still in use.
        let Some(registry) = REVOCATION_JOURNAL_LOCKS.get() else {
            return;
        };
        let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(existing) = registry.get(&self.key).and_then(Weak::upgrade) else {
            registry.remove(&self.key);
            return;
        };
        // existing is a temporary strong reference and self.lock is the
        // lease being dropped. A count of two proves that no other lease was
        // created before the registry lock was acquired.
        if Arc::ptr_eq(&existing, &self.lock) && Arc::strong_count(&existing) == 2 {
            registry.remove(&self.key);
        }
    }
}

/// Opt-in counters for revocation journal mutexes.
///
/// Enable the `lock-diagnostics` feature to collect these values. The default
/// build keeps the same lock path without taking a timestamp on each access.
#[cfg(feature = "lock-diagnostics")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevocationJournalLockStats {
    pub acquisitions: u64,
    pub contended: u64,
    pub waited_ns: u64,
}

#[cfg(feature = "lock-diagnostics")]
static REVOCATION_JOURNAL_ACQUISITIONS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "lock-diagnostics")]
static REVOCATION_JOURNAL_CONTENDED: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "lock-diagnostics")]
static REVOCATION_JOURNAL_WAITED_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "lock-diagnostics")]
pub fn revocation_journal_lock_stats() -> RevocationJournalLockStats {
    RevocationJournalLockStats {
        acquisitions: REVOCATION_JOURNAL_ACQUISITIONS.load(Ordering::Relaxed),
        contended: REVOCATION_JOURNAL_CONTENDED.load(Ordering::Relaxed),
        waited_ns: REVOCATION_JOURNAL_WAITED_NS.load(Ordering::Relaxed),
    }
}

#[cfg(feature = "lock-diagnostics")]
fn record_revocation_journal_acquisition() {
    REVOCATION_JOURNAL_ACQUISITIONS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn lock_revocation_journal<'a>(lock: &'a Mutex<()>) -> std::sync::MutexGuard<'a, ()> {
    #[cfg(feature = "lock-diagnostics")]
    {
        use std::sync::TryLockError;
        record_revocation_journal_acquisition();
        match lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let started = std::time::Instant::now();
                let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                REVOCATION_JOURNAL_CONTENDED.fetch_add(1, Ordering::Relaxed);
                REVOCATION_JOURNAL_WAITED_NS.fetch_add(
                    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64,
                    Ordering::Relaxed,
                );
                guard
            }
        }
    }
    #[cfg(not(feature = "lock-diagnostics"))]
    {
        lock.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn journal_lock_for(path: Option<&Path>) -> Option<JournalLockLease> {
    let path = path?;
    // Canonicalizing the parent makes relative and absolute opens share the
    // same lock even before the sidecar itself exists. The database has
    // already been opened by the caller, so its parent normally exists. The
    // fallback still gives a stable key for unusual virtual filesystems.
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let key = path
        .file_name()
        .map(|name| parent.join(name))
        .unwrap_or_else(|| parent.join(path));
    let locks = REVOCATION_JOURNAL_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(PoisonError::into_inner);
    // Drop should remove dead entries, but reap them here as a fallback for
    // concurrent destruction and for any legacy registry state.
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = locks
        .get(&key)
        .and_then(Weak::upgrade)
        .unwrap_or_else(|| {
            let lock = Arc::new(Mutex::new(()));
            locks.insert(key.clone(), Arc::downgrade(&lock));
            lock
        });
    Some(JournalLockLease { key, lock })
}

/// The sidecar journal path for an archive database path, or None when the
/// path is not a filesystem database (for example :memory:).
pub(crate) fn revocation_journal_path(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    if text.is_empty() || text == ":memory:" || text.starts_with("file:") {
        return None;
    }
    let mut raw = path.as_os_str().to_os_string();
    raw.push(REVOCATION_JOURNAL_SUFFIX);
    Some(PathBuf::from(raw))
}

fn archive_key_hex(key: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(32);
    for byte in key {
        let _ = write!(out, "{:02x}", byte);
    }
    out
}

/// One entry of the sidecar journal: the grant id plus the fingerprint of
/// the live grants row it names. root is true for the grant whose DELETE
/// was requested; derived rows in the same delete closure are recorded with
/// root = false so they stay blocked too but only the root is retried.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RevocationJournalEntry {
    grant_id: i64,
    holder: String,
    verb: String,
    scope: String,
    node: i64,
    fields: Option<String>,
    at: i64,
    root: bool,
}

impl RevocationJournalEntry {
    fn from_row(row: &GrantRow, root: bool, at: i64) -> Self {
        Self {
            grant_id: row.0,
            holder: row.1.clone(),
            verb: row.2.clone(),
            scope: row.3.clone(),
            node: row.4,
            fields: row.5.clone(),
            at,
            root,
        }
    }
    fn matches_row(&self, row: &GrantRow) -> bool {
        self.holder == row.1
            && self.verb == row.2
            && self.scope == row.3
            && self.node == row.4
            && self.fields == row.5
    }
    fn into_pending(self) -> PendingGrantRevocation {
        PendingGrantRevocation {
            grant_id: self.grant_id,
            holder: self.holder,
            verb: match self.verb.as_str() {
                "read" => Verb::Read,
                "edit" => Verb::Edit,
                _ => Verb::Write,
            },
            scope: if self.scope == "node" { Scope::Node } else { Scope::Branch },
            node: self.node,
            fields: self.fields,
            at: self.at,
            root: self.root,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct RevocationJournalFile {
    version: u32,
    archive_key: String,
    entries: Vec<RevocationJournalEntry>,
}

/// One durable grant-revocation intent as stored in grant_revocations or
/// in the sidecar journal. The live grants row matching the fingerprint is
/// the one that must be denied and reclaimed; an id that now names a different
/// row is a reused key and is left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingGrantRevocation {
    pub grant_id: i64,
    pub holder: String,
    pub verb: Verb,
    pub scope: Scope,
    pub node: i64,
    pub fields: Option<String>,
    pub at: i64,
    pub root: bool,
}


impl PendingGrantRevocation {
    fn matches(&self, row: &GrantRow) -> bool {
        self.holder == row.1
            && self.verb.name() == row.2
            && self.scope.name() == row.3
            && self.node == row.4
            && self.fields == row.5
    }
}

fn encode(db: &Connection, v: &Value) -> Result<i64> {
    let s = v.to_string();
    encode_serialized(db, &s)
}

/// Store or reuse one serialized payload. `s` is the exact archive-body text
/// that the bucket hash and full-body equality lookup operate on.
fn encode_serialized(db: &Connection, s: &str) -> Result<i64> {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    let bucket = h.finish() as i64;
    // Hash is a lookup hint only; always compare the entire payload.
    if let Some(id) = db
        .query_row(
            "SELECT id FROM payloads WHERE bucket=? AND body=?",
            params![bucket, s],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    db.execute(
        "INSERT INTO payloads(bucket,body) VALUES(?,?)",
        params![bucket, s],
    )?;
    Ok(db.last_insert_rowid())
}

/// Exact check for whether two parsed JSON values serialize to the same text.
/// `Value`'s own equality is numeric for some number representations (for
/// example it treats +0.0 and -0.0 alike although JSON spells them differently),
/// so it is NOT used as the cache comparator. Strings are compared exactly;
/// arrays recursively in order; objects in the map's actual iteration order
/// (the order serde_json serializes, including under `preserve_order`); and
/// numbers by their exact canonical JSON spelling (distinguishing signed zero
/// and integer 1 from float 1.0). Null and booleans match only their variant.
fn serialization_exact(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x.to_string() == y.to_string(),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| serialization_exact(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter().zip(y.iter()).all(|((ka, va), (kb, vb))| {
                    ka == kb && serialization_exact(va, vb)
                })
        }
        _ => false,
    }
}

/// How many recently committed serialized payloads one writer connection keeps
/// for exact reuse. Two covers the paired heavy/light suffixes of one round
/// without letting a long-lived archive retain an unbounded value history.
const ENCODE_MEMO_CAPACITY: usize = 2;

/// Bounded MRU memo of payloads already committed on this `Archive`
/// connection, newest first. An entry is published only after its enclosing
/// transaction commits; `payloads` is append-only, so a committed row id cannot
/// disappear while this connection lives. Reopening the archive (including a
/// recovered writer) constructs a fresh empty memo, so ids never leak across
/// databases or writer instances.
#[derive(Clone, Default)]
struct EncodeMemo {
    entries: Vec<(Arc<Value>, i64)>,
}

impl EncodeMemo {
    /// Exact-serialization lookup. A hit moves the entry to the front, so the
    /// next eviction drops the least recently used committed payload.
    fn find(&mut self, value: &Value) -> Option<i64> {
        let index = self
            .entries
            .iter()
            .position(|(saved, _)| serialization_exact(saved.as_ref(), value))?;
        let entry = self.entries.remove(index);
        let id = entry.1;
        self.entries.insert(0, entry);
        Some(id)
    }

    /// Remember a payload inserted by the current transaction-local working
    /// copy. The caller publishes that copy only after COMMIT; a rollback drops
    /// it. Replacing an exact duplicate and truncating past the capacity keeps
    /// one entry per serialization and releases evicted `Arc`s immediately.
    fn remember(&mut self, value: Arc<Value>, id: i64) {
        if let Some(index) = self
            .entries
            .iter()
            .position(|(saved, _)| serialization_exact(saved.as_ref(), value.as_ref()))
        {
            self.entries.remove(index);
        }
        self.entries.insert(0, (value, id));
        if self.entries.len() > ENCODE_MEMO_CAPACITY {
            self.entries.truncate(ENCODE_MEMO_CAPACITY);
        }
        debug_assert!(self.entries.len() <= ENCODE_MEMO_CAPACITY);
    }
}

/// Serialize each segment item, reusing a recently committed payload whose
/// exact serialization equals this item's, without serializing, hashing, or
/// reading it back from SQLite for dedup. A miss follows the existing full
/// JSON/bucket/body/INSERT path and enters the memo's working copy only; that
/// copy is published after the enclosing transaction commits. The memo holds
/// at most `ENCODE_MEMO_CAPACITY` values. `serialization_exact` is the
/// equivalence predicate, so equal cache hits necessarily write the same JSON
/// bytes and keep the same row id.
fn segment_memo(
    db: &Connection,
    cp: i64,
    items: &[Arc<Value>],
    memo: &mut EncodeMemo,
) -> Result<()> {
    let mut ins = db.prepare_cached("INSERT INTO segments VALUES(?,?,?)")?;
    for (i, v) in items.iter().enumerate() {
        let id = if let Some(id) = memo.find(v.as_ref()) {
            id
        } else {
            let s = v.as_ref().to_string();
            let id = encode_serialized(db, &s)?;
            // The memo shares the immutable committed value; it never aliases
            // mutable state, and a transaction error drops only the local Arc.
            memo.remember(Arc::clone(v), id);
            id
        };
        ins.execute(params![cp, i as i64, id])?;
    }
    Ok(())
}

fn segment(db: &Connection, cp: i64, items: &[Value]) -> Result<()> {
    let mut ins = db.prepare_cached("INSERT INTO segments VALUES(?,?,?)")?;
    for (i, v) in items.iter().enumerate() {
        ins.execute(params![cp, i as i64, encode(db, v)?])?;
    }
    Ok(())
}

/// SQLite page size selected for new **ArchiveHost** databases. The larger
/// page reduces overflow-page and WAL bookkeeping for the multi-megabyte first
/// payload of an image round without changing durability, ordering or IDs.
/// SQLite keeps the existing page size when an older file is reopened.
/// Lower-level [`Archive::open`] / [`Archive::open_temporary`] keep SQLite's
/// default page size (tests relying on `limit_pages` stay byte-compatible);
/// [`ArchiveHost::ephemeral_limited`] likewise uses that legacy default.
pub(crate) const HOST_ARCHIVE_PAGE_SIZE_KIB: i64 = 32;

impl Archive {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_pragmas(path, false, None)
    }
    /// Host-owned durable archive: new files use the tuned page size; existing
    /// files retain their on-disk page size because SQLite only applies this
    /// pragma before the first table is created.
    pub(crate) fn open_host(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_pragmas(path, false, Some(HOST_ARCHIVE_PAGE_SIZE_KIB))
    }
    fn open_with_pragmas(path: impl AsRef<Path>, ephemeral: bool, page_size_kib: Option<i64>) -> Result<Self> {
        let path = path.as_ref();
        let journal = revocation_journal_path(path);
        let db = Connection::open(path)?;
        // A background writer or a second reader may hold the lock for one batch.
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        if let Some(kib) = page_size_kib {
            db.execute_batch(&format!("PRAGMA page_size={};", kib * 1024))?;
        }
        if ephemeral {
            // Must be set before the schema transaction: an ephemeral host file
            // should never pay a disk fsync on creation/SCHEMA/WAL setup.
            db.execute_batch("PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY;")?;
        }
        db.execute_batch(SCHEMA)?;
        migrate(&db)?;
        db.execute_batch("CREATE INDEX IF NOT EXISTS filed ON checkpoints(edited_into)")?;
        let (key, session) = db.query_row(
            "SELECT key,lower(hex(randomblob(12))) FROM archive",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let journal_lock = journal_lock_for(journal.as_deref());
        Ok(Self {
            db,
            pending_reads: Arc::default(),
            key,
            session,
            clock: Arc::new(wall_clock),
            journal,
            journal_lock,
            _cleanup: None,
            encode_memo: EncodeMemo::default(),
        })
    }
    /// Open a host-private temporary database. Same schema and real WAL as
    /// [`Archive::open`], with synchronous OFF because a crash of the owning
    /// host discards the whole ephemeral database anyway. This keeps the
    /// ephemeral mode from paying a disk fsync per writer batch while still
    /// using SQLite WAL locking instead of shared-cache table locks.
    ///
    /// Only for a **host-private** temporary path that is deleted on exit and
    /// never for `archive.path`: the caller-supplied durable file uses
    /// [`Archive::open`] and keeps SQLite's ordinary synchronous durability.
    pub fn open_temporary(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_pragmas(path, true, None)
    }
    /// Host-private ephemeral archive with the tuned page size for new files.
    /// `open_temporary` and `ephemeral_limited` intentionally keep legacy pages.
    pub(crate) fn open_temporary_host(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_pragmas(path, true, Some(HOST_ARCHIVE_PAGE_SIZE_KIB))
    }
    /// Test hook for the disk-full regression: cap this connection's database
    /// at `pages` SQLite pages (`PRAGMA max_page_count`), so a later write
    /// fails with `SQLITE_FULL` ("database or disk is full") when the cap is
    /// reached instead of filling the real disk. The cap is per connection and
    /// is not persisted in the file. Not an application entry point.
    #[doc(hidden)]
    pub fn limit_pages(&self, pages: u32) -> Result<()> {
        self.db.execute_batch(&format!("PRAGMA max_page_count = {pages}"))?;
        Ok(())
    }
    /// Keep `guard` alive until this connection is dropped. Used by the host
    /// temporary archive so every reader/writer/harness connection shares the
    /// same cleanup lifetime.
    pub fn with_cleanup<T: std::any::Any + Send + Sync + 'static>(mut self, guard: Arc<T>) -> Self {
        self._cleanup = Some(guard);
        self
    }
    pub(crate) fn share_read_failures(&mut self, owner: &Self) {
        self.pending_reads = owner.pending_reads.clone();
    }

    pub(crate) fn mark_failed_read_revoke(&self, grant_id: i64, holder: Option<&str>) {
        if let Some(holder) = holder {
            self.pending_reads.0.get_or_init(Mutex::default)
                .lock().unwrap_or_else(PoisonError::into_inner)
                .insert(grant_id, holder.to_owned());
        } else if let Some(pending) = self.pending_reads.0.get() {
            pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&grant_id);
        }
    }

    /// The raw `grants` row `id` names, or `None` after it was deleted.
    fn grant_row(&self, id: i64) -> Result<Option<GrantRow>> {
        Ok(self
            .db
            .query_row(
                "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants WHERE id=?1",
                [id],
                grant_row_from,
            )
            .optional()?)
    }

    /// All rows of the main-database intent table, roots and derived rows.
    fn db_grant_revocations(&self) -> Result<Vec<PendingGrantRevocation>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT grant_id,holder,verb,scope,node,fields,at,root FROM grant_revocations ORDER BY grant_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            out.push(PendingGrantRevocation {
                grant_id: row.0,
                holder: row.1,
                verb: match row.2.as_str() {
                    "read" => Verb::Read,
                    "edit" => Verb::Edit,
                    _ => Verb::Write,
                },
                scope: if row.3 == "node" { Scope::Node } else { Scope::Branch },
                node: row.4,
                fields: row.5,
                at: row.6,
                root: row.7 != 0,
            });
        }
        Ok(out)
    }

    /// Read and validate the sidecar journal for this archive. The raw file
    /// length is bounded BEFORE reading, parsing or comparing the archive key:
    /// an oversized journal (even one padded with whitespace around valid
    /// JSON) or one with a foreign key is refused by the 4MiB cap first; a
    /// within-cap file belonging to another archive key is ignored (None). A
    /// corrupt file is an error (the host refuses to guess and fails closed).
    /// The read itself is capped at 4MiB + 1 byte, so a file that grew after
    /// the metadata check is rejected as Limit without unbounded allocation.
    fn read_journal(&self) -> Result<Option<Vec<RevocationJournalEntry>>> {
        use std::io::Read as _;
        let Some(path) = self.journal.as_deref() else {
            return Ok(None);
        };
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::Io(error)),
        };
        let max = REVOCATION_JOURNAL_MAX_BYTES as u64;
        if metadata.len() > max {
            return Err(Error::Limit);
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::Io(error)),
        };
        let mut bytes = Vec::with_capacity(metadata.len().min(max) as usize);
        file.take(max + 1).read_to_end(&mut bytes).map_err(Error::Io)?;
        if bytes.len() as u64 > max {
            return Err(Error::Limit);
        }
        let file: RevocationJournalFile = serde_json::from_slice(&bytes)?;
        if file.version != REVOCATION_JOURNAL_VERSION {
            return Err(Error::Invalid);
        }
        if file.archive_key != archive_key_hex(&self.key) {
            return Ok(None);
        }
        if file.entries.len() > REVOCATION_JOURNAL_MAX_ENTRIES {
            return Err(Error::Limit);
        }
        Ok(Some(file.entries))
    }

    /// Atomic snapshot replacement: write a complete temp file, fsync it,
    /// rename it over the journal, then best-effort fsync the directory. The
    /// caller holds this archive's journal lock.
    fn write_journal_file(&self, entries: &[RevocationJournalEntry]) -> Result<()> {
        let Some(path) = self.journal.as_ref() else {
            return Ok(());
        };
        let mut sorted = entries.to_vec();
        sorted.sort_by(|a, b| a.grant_id.cmp(&b.grant_id).then_with(|| b.root.cmp(&a.root)));
        sorted.dedup_by(|a, b| a.grant_id == b.grant_id);
        if sorted.len() > REVOCATION_JOURNAL_MAX_ENTRIES {
            return Err(Error::Limit);
        }
        let json = serde_json::to_vec(&RevocationJournalFile {
            version: REVOCATION_JOURNAL_VERSION,
            archive_key: archive_key_hex(&self.key),
            entries: sorted,
        })?;
        if json.len() > REVOCATION_JOURNAL_MAX_BYTES {
            return Err(Error::Limit);
        }
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("revocations");
        let n = REVOCATION_JOURNAL_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), n));
        let result = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&json)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)?;
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(Error::Io)
    }

    fn journal_merge(&self, fresh: &[RevocationJournalEntry]) -> Result<()> {
        if self.journal.is_none() || fresh.is_empty() {
            return Ok(());
        }
        let Some(lock) = self.journal_lock.as_ref().map(JournalLockLease::mutex) else {
            return Ok(());
        };
        let _guard = lock_revocation_journal(lock);
        let existing = match self.read_journal() {
            Ok(Some(entries)) => entries,
            Ok(None) => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut by_id: HashMap<i64, RevocationJournalEntry> =
            existing.into_iter().map(|entry| (entry.grant_id, entry)).collect();
        for entry in fresh {
            by_id.insert(entry.grant_id, entry.clone());
        }
        let entries: Vec<_> = by_id.into_values().collect();
        self.write_journal_file(&entries)
    }

    fn journal_remove_ids(&self, ids: &[i64]) -> Result<()> {
        if self.journal.is_none() || ids.is_empty() {
            return Ok(());
        }
        let Some(lock) = self.journal_lock.as_ref().map(JournalLockLease::mutex) else {
            return Ok(());
        };
        let _guard = lock_revocation_journal(lock);
        let existing = match self.read_journal() {
            Ok(Some(entries)) => entries,
            Ok(None) => return Ok(()),
            Err(error) => return Err(error),
        };
        let before = existing.len();
        let kept: Vec<_> = existing
            .into_iter()
            .filter(|entry| !ids.contains(&entry.grant_id))
            .collect();
        if kept.len() != before {
            self.write_journal_file(&kept)?;
        }
        Ok(())
    }

    /// Every live row in the recursive delete closure of grant_id (root and
    /// all rows whose derived_from chain leads to it).
    fn grant_closure(&self, grant_id: i64) -> Result<Vec<GrantRow>> {
        let mut stmt = self.db.prepare_cached(
            "WITH RECURSIVE gone(id) AS (SELECT ?1 UNION SELECT g.id FROM grants g JOIN gone ON g.derived_from=gone.id)
             SELECT g.id,g.holder,g.verb,g.scope,g.node,g.fields,g.issuer,g.derived_from,g.at
             FROM grants g JOIN gone ON g.id=gone.id ORDER BY g.id",
        )?;
        let rows = stmt.query_map([grant_id], grant_row_from)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Durable intent roots still waiting for their grant row to be reclaimed:
    /// the root rows in the main intent table plus root entries in the sidecar
    /// journal. Only roots are retried; derived rows are blocked by id and go
    /// away with the root's recursive DELETE.
    pub(crate) fn pending_grant_revocations(&self) -> Result<Vec<PendingGrantRevocation>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for rev in self.db_grant_revocations()? {
            if rev.root && seen.insert(rev.grant_id) {
                out.push(rev);
            }
        }
        for entry in self.read_journal()?.unwrap_or_default() {
            if !entry.root || !seen.insert(entry.grant_id) {
                continue;
            }
            if self.grant_row(entry.grant_id)?.is_some_and(|row| entry.matches_row(&row)) {
                out.push(entry.into_pending());
            }
        }
        out.sort_by_key(|rev| rev.grant_id);
        Ok(out)
    }

    fn forget_grant_revocation(&self, grant_id: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM grant_revocations WHERE grant_id=?1", [grant_id])?;
        Ok(())
    }

    /// Re-establish the fail-closed blocks for durable revocation intents
    /// when the archive is mounted by an ArchiveHost (and therefore by a
    /// resuming host). Both the main intent table and the sidecar journal are
    /// loaded before any connection is handed out. Stale intents whose grant
    /// row is gone, or whose id now names a different grant, are forgotten
    /// instead of blocking a successor. A raw Archive::open is a raw ACL
    /// connection and does not call this; the host opens through ArchiveHost.
    pub(crate) fn adopt_pending_revocation_blocks(&mut self) -> Result<()> {
        for rev in self.db_grant_revocations()? {
            match self.grant_row(rev.grant_id)? {
                Some(row) if rev.matches(&row) => {
                    self.mark_failed_read_revoke(rev.grant_id, Some(&row.1));
                }
                _ => {
                    self.forget_grant_revocation(rev.grant_id)?;
                }
            }
        }
        let Some(entries) = self.read_journal()? else {
            return Ok(());
        };
        let before = entries.len();
        let mut kept = Vec::new();
        for entry in entries {
            match self.grant_row(entry.grant_id)? {
                Some(row) if entry.matches_row(&row) => {
                    self.mark_failed_read_revoke(entry.grant_id, Some(&row.1));
                    kept.push(entry);
                }
                _ => {}
            }
        }
        if kept.len() != before {
            if let Some(lock) = self.journal_lock.as_ref().map(JournalLockLease::mutex) {
                let _guard = lock_revocation_journal(lock);
                // Best effort: even if pruning cannot be written,
                // revoked_grant_ids checks each journal entry against the live
                // row fingerprint.
                let _ = self.write_journal_file(&kept);
            }
        }
        Ok(())
    }

    /// Grant ids currently blocked from authorizing reads: in-process
    /// fail-closed markers, matching main-table intents, and matching sidecar
    /// journal entries. Used by the non-host read surface (cover / SQL
    /// projection), so even a raw Archive connection cannot select rows
    /// through a revoked row. Each durable id is matched against its live
    /// fingerprint so a reused rowid never blocks its successor.
    fn revoked_grant_ids(&self) -> Result<HashSet<i64>> {
        let mut ids = self.pending_reads.ids();
        for rev in self.db_grant_revocations()? {
            if self.grant_row(rev.grant_id)?.is_some_and(|row| rev.matches(&row)) {
                ids.insert(rev.grant_id);
            }
        }
        for entry in self.read_journal()?.unwrap_or_default() {
            if self.grant_row(entry.grant_id)?.is_some_and(|row| entry.matches_row(&row)) {
                ids.insert(entry.grant_id);
            }
        }
        Ok(ids)
    }

    /// Run the main-database attempt of a revocation: write main-table intents
    /// for the whole live delete closure and recursively DELETE the root. On a
    /// failed DELETE the transaction still commits the intents (ABORT rolls
    /// back only the statement). Returns the live closure rows on success or
    /// Ok(None) for a missing/reused row; the caller handles journal/pending
    /// cleanup.
    fn revoke_grant_transaction(&mut self, grant_id: i64, at: i64) -> Result<Option<Vec<GrantRow>>> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare_cached(
            "WITH RECURSIVE gone(id) AS (SELECT ?1 UNION SELECT g.id FROM grants g JOIN gone ON g.derived_from=gone.id)
             SELECT g.id,g.holder,g.verb,g.scope,g.node,g.fields,g.issuer,g.derived_from,g.at
             FROM grants g JOIN gone ON g.id=gone.id ORDER BY g.id",
        )?;
        let closure: Vec<GrantRow> = stmt
            .query_map([grant_id], grant_row_from)?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let Some(root_row) = closure.iter().find(|row| row.0 == grant_id).cloned() else {
            tx.execute("DELETE FROM grant_revocations WHERE grant_id=?1", [grant_id])?;
            tx.commit()?;
            return Ok(None);
        };
        let existing = tx
            .query_row(
                "SELECT holder,verb,scope,node,fields,at FROM grant_revocations WHERE grant_id=?1",
                [grant_id],
                |r| -> rusqlite::Result<(String, String, String, i64, Option<String>, i64)> {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                },
            )
            .optional()?;
        if let Some((holder, verb, scope, node, fields, _)) = &existing {
            if *holder != root_row.1
                || *verb != root_row.2
                || *scope != root_row.3
                || *node != root_row.4
                || *fields != root_row.5
            {
                // The old row is gone and its id was reused by a different
                // grant: never revoke the successor on behalf of a stale intent.
                for row in &closure {
                    tx.execute("DELETE FROM grant_revocations WHERE grant_id=?1", [row.0])?;
                }
                tx.commit()?;
                return Ok(None);
            }
        }
        let root_at = existing.as_ref().map_or(at, |entry| entry.5);
        for row in &closure {
            let (holder, verb, scope, node, fields) = (
                row.1.clone(),
                row.2.clone(),
                row.3.clone(),
                row.4,
                row.5.clone(),
            );
            let is_root = row.0 == grant_id;
            tx.execute(
                "INSERT INTO grant_revocations(grant_id,holder,verb,scope,node,fields,at,root) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(grant_id) DO UPDATE SET holder=excluded.holder,verb=excluded.verb,scope=excluded.scope,node=excluded.node,fields=excluded.fields,at=excluded.at,root=excluded.root",
                params![
                    row.0,
                    holder,
                    verb,
                    scope,
                    node,
                    fields,
                    if is_root { root_at } else { at },
                    if is_root { 1i64 } else { 0i64 }
                ],
            )?;
        }
        match tx.execute(
            "WITH RECURSIVE gone(id) AS (SELECT ?1 UNION SELECT g.id FROM grants g JOIN gone ON g.derived_from=gone.id)
             DELETE FROM grants WHERE id IN (SELECT id FROM gone)",
            [grant_id],
        ) {
            Ok(removed) if removed > 0 => {
                for row in &closure {
                    tx.execute("DELETE FROM grant_revocations WHERE grant_id=?1", [row.0])?;
                }
                tx.commit()?;
                Ok(Some(closure))
            }
            Ok(_) => {
                // A RAISE(IGNORE) trigger can leave the row in place without an
                // error. Keep the intents committed and report failure: never
                // treat a still-present row as revoked.
                tx.commit()?;
                Err(Error::Unavailable)
            }
            Err(error) => {
                // RAISE(ABORT) rolls back only the failing DELETE statement.
                // Commit the intents alone: the grants rows are still present and
                // a crash/restart must stay fail-closed until they are reclaimed.
                tx.commit()?;
                Err(Error::Sql(error))
            }
        }
    }

    /// Revoke one grant id as the trusted host with a durable intent. The
    /// sidecar journal is written and fsync'ed BEFORE the main-database
    /// transaction starts, so even a BEGIN IMMEDIATE that cannot start (another
    /// connection holds the write lock beyond busy_timeout) or a DELETE that
    /// fails leaves a durable intent for the root and every derived row in its
    /// closure. The main DB then writes matching intent rows and recursively
    /// deletes; on success both intent stores are cleared. On failure the ids
    /// are also blocked in this process. A sidecar write failure is never
    /// reported as success: if the main DB also fails, Err is returned and
    /// in-memory fail-closed remains; if the main DB delete succeeds the
    /// revocation really happened and Ok is truthful. Missing rows or ids now
    /// naming a different fingerprint are stale intents and are not revoked.
    pub(crate) fn revoke_grant_with_intent(&mut self, grant_id: i64) -> Result<bool> {
        let at = (self.clock)();
        let closure = self.grant_closure(grant_id)?;
        let Some(root_row) = closure.iter().find(|row| row.0 == grant_id).cloned() else {
            self.forget_grant_revocation(grant_id)?;
            self.pending_reads.forget(grant_id);
            let _ = self.journal_remove_ids(&[grant_id]);
            return Ok(false);
        };
        // Stale DB intent for a reused id: do not write a new intent for, or
        // delete, the successor row.
        if let Some(existing) = self
            .db
            .query_row(
                "SELECT holder,verb,scope,node,fields FROM grant_revocations WHERE grant_id=?1",
                [grant_id],
                |r| -> rusqlite::Result<(String, String, String, i64, Option<String>)> {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                },
            )
            .optional()?
        {
            if existing.0 != root_row.1
                || existing.1 != root_row.2
                || existing.2 != root_row.3
                || existing.3 != root_row.4
                || existing.4 != root_row.5
            {
                self.forget_grant_revocation(grant_id)?;
                self.pending_reads.forget(grant_id);
                let _ = self.journal_remove_ids(&[grant_id]);
                return Ok(false);
            }
        }
        // Same stale check for a sidecar root entry.
        match self.read_journal() {
            Ok(Some(entries)) => {
                if let Some(entry) = entries.iter().find(|entry| entry.grant_id == grant_id && entry.root) {
                    if !entry.matches_row(&root_row) {
                        let _ = self.journal_remove_ids(&[grant_id]);
                        self.forget_grant_revocation(grant_id)?;
                        self.pending_reads.forget(grant_id);
                        return Ok(false);
                    }
                }
            }
            Ok(None) => {}
            Err(_) => {}
        }
        let fresh: Vec<RevocationJournalEntry> = closure
            .iter()
            .map(|row| RevocationJournalEntry::from_row(row, row.0 == grant_id, at))
            .collect();
        // 1. Durable sidecar first: independent of the main DB write lock.
        let journal_error = self.journal_merge(&fresh).err();
        // 2. Then attempt the main DB transaction (writes matching intents and
        //    recursively deletes; its own error is returned to the caller).
        let tx_result = self.revoke_grant_transaction(grant_id, at);
        match tx_result {
            Ok(Some(deleted)) => {
                // The row and derived rows are gone; clear both intent stores.
                for row in &deleted {
                    self.pending_reads.forget(row.0);
                }
                let ids: Vec<i64> = deleted.iter().map(|row| row.0).collect();
                let _ = self.journal_remove_ids(&ids);
                Ok(true)
            }
            Ok(None) => {
                for row in &closure {
                    self.pending_reads.forget(row.0);
                }
                let _ = self.journal_remove_ids(&[grant_id]);
                Ok(false)
            }
            Err(error) => {
                // The main DB could not start/commit its transaction or the
                // DELETE failed. The sidecar (and possibly the main table) holds
                // the intent; block every closure id in this process too.
                for row in &closure {
                    self.mark_failed_read_revoke(row.0, Some(&row.1));
                }
                let _ = journal_error;
                Err(error)
            }
        }
    }

    /// Replace the wall clock that stamps grants and the edit index.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }
    /// Insert only unsaved ancestors. Publish their ids after COMMIT.
    pub fn save(&mut self, point: &Arc<CachePoint>) -> Result<i64> {
        Ok(self.save_batch(std::slice::from_ref(point))?.0)
    }
    /// Returns the id of the last point and the highest id written so far.
    fn save_batch(&mut self, points: &[Arc<CachePoint>]) -> Result<(i64, i64)> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut staged = std::collections::HashMap::new();
        let mut stamps = Vec::new();
        let mut last = None;
        let mut top = 0;
        // Only committed payload ids enter this local memo; on any error or
        // rollback it is dropped and the previous committed memo stays intact.
        let mut memo = self.encode_memo.clone();
        for point in points {
            let mut path = vec![];
            let mut parent = None;
            let mut cur = Some(point);
            while let Some(p) = cur {
                if let Some(id) = staged.get(&Arc::as_ptr(p)).copied().or_else(|| {
                    p.storage
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(k, _)| *k == self.key)
                        .map(|x| x.1)
                }) {
                    parent = Some(id);
                    break;
                }
                path.push(p);
                cur = p.parent();
            }
            if path.is_empty() {
                last = parent;
                continue;
            }
            let catalog = if let Some(id) = parent {
                tx.query_row("SELECT catalog FROM checkpoints WHERE id=?", [id], |r| {
                    r.get(0)
                })?
            } else {
                encode(&tx, &json!([point.protocol, point.core.as_ref()]))?
            };
            // A committed continuation inherits every content category and the
            // highest clearance of the archived prefix it attaches to. The prefix
            // may be an ordinary commit, an Edit/compaction node, a saved
            // projection chain, or a budget-trimmed synthetic root. The last one
            // has no saved parent yet; it carries provenance on the CachePoint
            // until its first save, including when it is an unsaved ancestor in
            // this same batch. Combine every marker in the unsaved path with
            // the direct saved parent (union classes, max clearance) so neither
            // a cut root nor a first continuation can be lowered.
            let mut inherited_classes: i64 = 0;
            let mut inherited_clearance: i64 = 0;
            let mut inherited_item_labeled: i64 = 0;
            if let Some(id) = parent {
                let (classes, clearance, item_labeled): (i64, i64, i64) = tx.query_row(
                    "SELECT content_classes,clearance,item_labeled FROM checkpoints WHERE id=?",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                inherited_classes |= classes;
                inherited_clearance = inherited_clearance.max(clearance);
                inherited_item_labeled = item_labeled;
            }
            for p in &path {
                if let Some(provenance) = *p
                    .provenance
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    inherited_classes |= i64::from(provenance.content_classes);
                    inherited_clearance = inherited_clearance.max(provenance.clearance);
                }
            }
            for p in path.into_iter().rev() {
                let (run, trigger, turn, ring) = match p.origin {
                    Some((h, seq, r)) => (
                        Some(format!("{}-{}", self.session, h.kernel)),
                        Some(crate::harness::id(h)),
                        Some(i64::try_from(seq).map_err(|_| Error::Limit)?),
                        Some(match r {
                            Ring::System => 0,
                            Ring::Supervisor => 1,
                            Ring::Reactor => 2,
                        }),
                    ),
                    None => (None, None, None, None),
                };
                tx.execute("INSERT INTO checkpoints(parent,catalog,run,trigger_id,turn_no,ring,clearance,content_classes,item_labeled) VALUES(?,?,?,?,?,?,?,?,?)",params![parent,catalog,run,trigger,turn,ring,inherited_clearance,inherited_classes,inherited_item_labeled])?;
                let id = tx.last_insert_rowid();
                top = top.max(id);
                segment_memo(&tx, id, &p.delta, &mut memo)?;
                // Continuations copy the explicit item-label rows (including
                // zero/public rows) from their parent view. The marker travels
                // too; if rows were lost on rollback the view fails closed.
                if let Some(pid) = parent {
                    let inherited_rows: Vec<(i64, i64)> = {
                        let mut stmt = tx.prepare_cached("SELECT pos,content_classes FROM item_content_labels WHERE node=?")?;
                        let rows = stmt.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?;
                        rows.collect::<rusqlite::Result<_>>()?
                    };
                    let inherited_len = i64::try_from(inherited_rows.len()).map_err(|_| Error::Limit)?;
                    if !inherited_rows.is_empty() {
                        let mut insert_label = tx.prepare_cached(
                            "INSERT INTO item_content_labels(node,pos,content_classes) VALUES(?,?,?)",
                        )?;
                        for (pos, classes) in inherited_rows {
                            insert_label.execute(params![id, pos, classes])?;
                        }
                    }
                    // New delta items appended by this commit are public by default
                    // but still get explicit zero rows so every logical position of
                    // the marked child view is present for future projections.
                    if inherited_item_labeled != 0 {
                        for offset in 0..p.delta.len() {
                            tx.execute(
                                "INSERT INTO item_content_labels(node,pos,content_classes) VALUES(?,?,0)",
                                params![id, inherited_len + i64::try_from(offset).map_err(|_| Error::Limit)?],
                            )?;
                        }
                    }
                }
                staged.insert(Arc::as_ptr(p), id);
                stamps.push((p, id));
                parent = Some(id);
            }
            last = parent;
        }
        bump_item_label_revision(&tx)?;
        tx.commit()?;
        self.encode_memo = memo;
        for (p, id) in stamps {
            p.storage.lock().unwrap().push((self.key, id));
        }
        Ok((last.ok_or(Error::Invalid)?, top))
    }

    /// Host only. Reconstitutes the actual prefix chain, never follows audit links.
    pub fn load(&self, id: i64) -> Result<Arc<CachePoint>> {
        let catalog: String = self.db.query_row(
            "SELECT body FROM checkpoints c JOIN payloads p ON c.catalog=p.id WHERE c.id=?",
            [id],
            |r| r.get(0),
        )?;
        let (protocol, core) = serde_json::from_str::<(_, Vec<Value>)>(&catalog)?;
        let core = Arc::new(core);
        let mut lineage = self.db.prepare_cached(
            "WITH RECURSIVE path(id,parent) AS (
            SELECT id,parent FROM checkpoints WHERE id=? UNION ALL
            SELECT c.id,c.parent FROM checkpoints c JOIN path p ON c.id=p.parent WHERE c.id<p.id)
            SELECT id FROM path ORDER BY id",
        )?;
        let mut items = self
            .db
            .prepare_cached("SELECT body FROM items WHERE cp=? ORDER BY pos")?;
        let mut parent = None;
        for row in lineage.query_map([id], |r| r.get::<_, i64>(0))? {
            let cp = row?;
            let mut delta = vec![];
            for v in items.query_map([cp], |r| r.get::<_, String>(0))? {
                delta.push(serde_json::from_str(&v?)?)
            }
            parent = Some(Arc::new(CachePoint {
                parent,
                delta: delta.into_iter().map(Arc::new).collect(),
                protocol,
                core: core.clone(),
                mentions: OnceLock::new(),
                origin: None,
                storage: std::sync::Mutex::new(vec![(self.key, cp)]),
                provenance: Default::default(),
            }));
        }
        parent.ok_or(Error::Invalid)
    }

    /// Whole-item editing by the trusted host. Replacements are inert user
    /// messages, never tool calls.
    pub fn edit(&mut self, id: i64, ops: &[Op]) -> Result<i64> {
        self.edit_as(&Principal::host(), id, None, ops)
    }

    /// pos is zero-based in the reconstructed history. part selects a content block.
    pub fn edit_field(
        &mut self,
        id: i64,
        pos: usize,
        part: Option<usize>,
        ops: &[Op],
    ) -> Result<i64> {
        self.edit_field_as(&Principal::host(), id, None, pos, part, ops)
    }

    /// The same edit on behalf of `who`. Authorization is checked before any
    /// archive content is read, so a denied caller learns nothing about it.
    /// `into` files the result into another branch, which additionally needs
    /// write access to that branch.
    pub fn edit_as(
        &mut self,
        who: &Principal,
        id: i64,
        into: Option<i64>,
        ops: &[Op],
    ) -> Result<i64> {
        let authority = self.authorize(who, id, into)?;
        let p = self.load_for(who, id)?;
        let src: Vec<_> = p.items().collect();
        let indices: Vec<_> = (0..src.len()).map(Ok::<usize, String>).collect();
        let plan = splice(&indices, ops, |s| vec![Err(s.to_owned())])?;
        let kept: HashSet<_> = plan
            .iter()
            .filter_map(|x| x.as_ref().ok().copied())
            .collect();
        for (i, item) in src.iter().enumerate() {
            if !kept.contains(&i) && matches!(item["role"].as_str(), Some("system" | "developer")) {
                return Err(Error::Protected);
            }
        }
        let items: Vec<_> = plan
            .into_iter()
            .map(|x| match x {
                Ok(i) => src[i].clone(),
                Err(s) => json!({"role":"user","content":s}),
            })
            .collect();
        let src_labels = self.item_label_vector(id, src.len())?;
        let labels = splice_item_labels(&src_labels, ops)?;
        self.publish(id, into, &items, who, &authority, "items", None, None, ops, None, Some(&labels))
    }

    pub fn edit_field_as(
        &mut self,
        who: &Principal,
        id: i64,
        into: Option<i64>,
        pos: usize,
        part: Option<usize>,
        ops: &[Op],
    ) -> Result<i64> {
        let authority = self.authorize(who, id, into)?;
        let p = self.load_for(who, id)?;
        let mut items: Vec<_> = p.items().cloned().collect();
        let labels = self.item_label_vector(id, items.len())?;
        let item = items.get_mut(pos).ok_or(Error::Invalid)?;
        if !matches!(item["role"].as_str(), Some("user" | "assistant")) {
            return Err(Error::Protected);
        }
        let assistant = item["role"] == "assistant";
        if let Some(obj) = item.as_object_mut() {
            obj.remove("id");
        }
        let content = item.get_mut("content").ok_or(Error::Invalid)?;
        let field = if let Some(n) = part {
            let block = content.get_mut(n).ok_or(Error::Invalid)?;
            if block["type"]
                != if assistant {
                    "output_text"
                } else {
                    "input_text"
                }
            {
                return Err(Error::Invalid);
            }
            if assistant && let Some(obj) = block.as_object_mut() {
                obj.remove("logprobs");
                obj.insert("annotations".into(), json!([]));
            }
            block.get_mut("text").ok_or(Error::Invalid)?
        } else {
            content
        };
        *field = Value::String(edit_text(field.as_str().ok_or(Error::Invalid)?, ops)?);
        self.publish(
            id,
            into,
            &items,
            who,
            &authority,
            "field",
            Some(pos),
            part,
            ops,
            None,
            Some(&labels),
        )
    }

    /// Host-only low-privilege projection: edit `id` into a new, independent,
    /// self-contained checkpoint whose categories are explicitly cleared. The
    /// replacement text comes from `ops` (the host/refining agent supplies its
    /// redaction markers); the source node, its bytes and its categories stay
    /// untouched. Only the trusted host may lower categories: a high-privilege
    /// non-host editor first calls `edit_as` and asks the host to relabel that
    /// result with [`Archive::label_content`].
    pub fn project_context(&mut self, who: &Principal, id: i64, ops: &[Op]) -> Result<i64> {
        if !who.is_host() {
            return Err(Error::Protected);
        }
        let authority = self.authorize(who, id, None)?;
        let p = self.load_for(who, id)?;
        let src: Vec<_> = p.items().collect();
        let indices: Vec<_> = (0..src.len()).map(Ok::<usize, String>).collect();
        let plan = splice(&indices, ops, |s| vec![Err(s.to_owned())])?;
        let kept: HashSet<_> = plan.iter().filter_map(|x| x.as_ref().ok().copied()).collect();
        for (i, item) in src.iter().enumerate() {
            if !kept.contains(&i) && matches!(item["role"].as_str(), Some("system" | "developer")) {
                return Err(Error::Protected);
            }
        }
        let items: Vec<_> = plan
            .into_iter()
            .map(|x| match x {
                Ok(i) => src[i].clone(),
                Err(s) => json!({"role":"user","content":s}),
            })
            .collect();
        // A host-explicit project_context is a trusted sanitized fork: its
        // supplied ops/markers are the authority, so item labels are explicitly
        // cleared to public on the projection (source labels remain untouched).
        let cleared = vec![ContentClass::NONE; items.len()];
        self.publish(id, None, &items, who, &authority, "items", None, None, ops, Some(ContentClass::NONE.bits()), Some(&cleared))
    }

    /// Host-only item-aware public projection. Requires explicit per-item labels
    /// on the source view (`item_labeled=1`, every logical position present);
    /// keeps items whose label is a subset of `allowed`, replaces every other
    /// non-protected item with `redaction_marker`, and publishes a new
    /// self-contained node whose content_classes is the union of the *kept* item
    /// labels and whose clearance is 0. Nothing is auto-classified: an
    /// unlabeled or rollback-damaged view fails closed instead of copying raw
    /// items as public. Source bytes, labels and head are untouched.
    pub fn project_visible(
        &mut self,
        who: &Principal,
        id: i64,
        allowed: ContentClass,
        redaction_marker: &str,
    ) -> Result<i64> {
        if !who.is_host() { return Err(Error::Protected); }
        let authority = self.authorize(who, id, None)?;
        let p = self.load_for(who, id)?;
        let src: Vec<_> = p.items().collect();
        let (labeled, node_classes): (i64, i64) = self.db.query_row(
            "SELECT item_labeled,content_classes FROM checkpoints WHERE id=?", [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.ok_or(Error::Invalid)?;
        if labeled == 0 {
            return Err(Error::Invalid);
        }
        let labels_check = self.item_label_vector(id, src.len())?;
        let covered = labels_check.iter().fold(0u16, |acc, label| acc | label.bits());
        if ((node_classes as u16) & !covered) != 0 {
            return Err(Error::Invalid);
        }
        let labels = labels_check;
        let mut items = Vec::with_capacity(src.len());
        let mut out_labels = Vec::with_capacity(src.len());
        let mut union = ContentClass::NONE;
        for (item, label) in src.iter().zip(labels) {
            if (label.bits() & !allowed.bits()) == 0 {
                items.push((*item).clone());
                out_labels.push(label);
                union = union | label;
            } else {
                if matches!(item["role"].as_str(), Some("system" | "developer")) {
                    return Err(Error::Protected);
                }
                items.push(json!({"role":"user","content":redaction_marker}));
                out_labels.push(ContentClass::NONE);
            }
        }
        validate_pairs(&items)?;
        self.publish(
            id, None, &items, who, &authority, "visible_items", None, None, &[],
            Some(union.bits()), Some(&out_labels),
        )
    }
}

/// The grants that let one edit happen. `None` fields mean the trusted host.
struct Authority {
    edit: Option<i64>,
    read: Option<i64>,
    write: Option<i64>,
}

impl Archive {
    fn node_row(&self, id: i64) -> Result<(Option<i64>, Option<i64>, Option<i64>, i64)> {
        self.db
            .query_row(
                "SELECT parent,edited_from,edited_into,clearance FROM checkpoints WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or(Error::Invalid)
    }
    /// The structural prefix chain, root first, as (id, clearance).
    fn lineage(&self, id: i64) -> Result<Vec<(i64, i64)>> {
        let mut stmt = self.db.prepare_cached(
            "WITH RECURSIVE path(id,parent,clearance) AS (
            SELECT id,parent,clearance FROM checkpoints WHERE id=? UNION ALL
            SELECT c.id,c.parent,c.clearance FROM checkpoints c JOIN path p ON c.id=p.parent WHERE c.id<p.id)
            SELECT id,clearance FROM path ORDER BY id",
        )?;
        let chain = stmt
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if chain.is_empty() {
            return Err(Error::Invalid);
        }
        Ok(chain)
    }
    /// The branch a node belongs to and its own clearance. An edit belongs to
    /// the branch it was filed into; any other node to its lineage root.
    fn locate(&self, id: i64) -> Result<(i64, i64)> {
        let (_, _, filed, clearance) = self.node_row(id)?;
        let branch = match filed {
            Some(b) => b,
            None => self.lineage(id)?[0].0,
        };
        Ok((branch, clearance))
    }
    fn branch_of(&self, id: i64) -> Result<i64> {
        Ok(self.locate(id)?.0)
    }
    /// Most permissive grant of `verb` covering `node`: a `node` grant on that
    /// exact node, or a `branch` grant stored at any branch root whose coverage
    /// includes it. The recursive `up` walk is the reverse of `cover`'s
    /// downward closure: from `node` through its `parent` chain and every
    /// `edited_into` branch an edit on that chain was filed into. `locate`/
    /// `branch_of` keep their documented single-branch answer; a node may be
    /// covered by several branch grants (for example the root R and the edit
    /// branch root E for a child C of E). `clearance` is the node's own.
    fn find_at(
        &self,
        who: &Principal,
        verb: Verb,
        node: i64,
        clearance: i64,
    ) -> Result<Option<Grant>> {
        if i64::from(who.clearance) < clearance {
            return Ok(None);
        }
        if !who.is_host() {
            let classes: i64 = self.db.query_row(
                "SELECT content_classes FROM checkpoints WHERE id=?",
                [node],
                |r| r.get(0),
            )?;
            if (classes as u16) & !who.allowed_classes.bits() != 0 {
                return Ok(None);
            }
        }
        // A grant whose revocation is pending in this host (in memory, loaded
        // from the durable intent, or marked after a failed DELETE) never
        // authorizes. Another live grant of the same holder covering the same
        // node is still considered below, so an unrelated source survives.
        let pending = self.pending_reads.ids();
        let mut stmt = self.db.prepare_cached(
            "WITH RECURSIVE up(id) AS (
               SELECT ?4 UNION
               SELECT c.parent FROM up u JOIN checkpoints c ON c.id=u.id WHERE c.parent IS NOT NULL UNION
               SELECT c.edited_into FROM up u JOIN checkpoints c ON c.id=u.id WHERE c.edited_into IS NOT NULL)
             SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants
             WHERE holder=?1 AND verb=?2 AND (node=?3 OR (scope='branch' AND node IN (SELECT id FROM up)))
             ORDER BY fields IS NULL DESC, id",
        )?;
        let mut rows = stmt
            .query_map(
                params![who.id, verb.name(), node, node],
                grant_row_from,
            )?;
        while let Some(row) = rows.next() {
            let grant = decode_grant(row?)?;
            if !pending.contains(&grant.id) {
                return Ok(Some(grant));
            }
        }
        Ok(None)
    }
    /// `write` authorizes the branch an edit is actually filed into, which is
    /// `branch_of(target)` (see `publish`: `into.unwrap_or(id)` is resolved
    /// through `branch_of` and stored as `edited_into`). Resolve that canonical
    /// branch root first, then match Write branch grants at every root whose
    /// coverage reaches it (the `up` walk from `branch`, the same set
    /// `cover(who, Verb::Write)` uses for the published node's branch).
    ///
    /// Checking the target node's own coverage instead would be unsound for an
    /// edit node E: E is covered by its edit-branch root E, but an edit filed
    /// into E is published under `branch_of(E)` (its `edited_into` ancestor),
    /// where an E-root Write grant does not reach. `into=Some(C)` (with
    /// `branch_of(C)=E`) is covered by both the E-root and the R-root Write
    /// grants because `up(E)` includes R; `into=Some(E)` (with
    /// `branch_of(E)=R`) is covered only by a Write grant reaching R because
    /// `up(R)` excludes E. Clearance and content classes remain those of the
    /// target node.
    fn find_write(&self, who: &Principal, target: i64) -> Result<Option<Grant>> {
        let (branch, clearance) = self.locate(target)?;
        if i64::from(who.clearance) < clearance {
            return Ok(None);
        }
        if !who.is_host() {
            let classes: i64 = self.db.query_row(
                "SELECT content_classes FROM checkpoints WHERE id=?",
                [target],
                |r| r.get(0),
            )?;
            if (classes as u16) & !who.allowed_classes.bits() != 0 {
                return Ok(None);
            }
        }
        let pending = self.pending_reads.ids();
        let mut stmt = self.db.prepare_cached(
            "WITH RECURSIVE up(id) AS (
               SELECT ?2 UNION
               SELECT c.parent FROM up u JOIN checkpoints c ON c.id=u.id WHERE c.parent IS NOT NULL UNION
               SELECT c.edited_into FROM up u JOIN checkpoints c ON c.id=u.id WHERE c.edited_into IS NOT NULL)
             SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants
             WHERE holder=?1 AND verb='write' AND scope='branch' AND node IN (SELECT id FROM up)
             ORDER BY id",
        )?;
        let mut rows = stmt
            .query_map(params![who.id, branch], grant_row_from)?;
        while let Some(row) = rows.next() {
            let grant = decode_grant(row?)?;
            if !pending.contains(&grant.id) {
                return Ok(Some(grant));
            }
        }
        Ok(None)
    }
    /// Checked before the archive is read. The caller needs edit access to
    /// the node and unrestricted read access to every node whose items the
    /// result republishes: the node's own lineage and, for an edit, the
    /// lineage it was derived from. A cross-branch edit also needs write
    /// access to the target branch. Ring never takes part.
    fn authorize(&self, who: &Principal, id: i64, into: Option<i64>) -> Result<Authority> {
        if who.is_host() {
            self.node_row(id)?;
            if let Some(t) = into {
                self.node_row(t)?;
            }
            return Ok(Authority {
                edit: None,
                read: None,
                write: None,
            });
        }
        // A missing source or target is answered exactly like an existing node
        // the caller has no rights to (Denied), never a distinct Invalid error
        // that would let an unauthorized caller probe node existence.
        let (_, edited_from, _, own_clearance) = match self.node_row(id) {
            Ok(row) => row,
            Err(Error::Invalid) => return Err(Error::Denied),
            Err(error) => return Err(error),
        };
        if let Some(t) = into {
            match self.node_row(t) {
                Ok(_) => {}
                Err(Error::Invalid) => return Err(Error::Denied),
                Err(error) => return Err(error),
            }
        }
        let edit = self
            .find_at(who, Verb::Edit, id, own_clearance)?
            .ok_or(Error::Denied)?;
        let mut chains = vec![self.lineage(id)?];
        if let Some(s) = edited_from {
            chains.push(self.lineage(s)?);
        }
        let mut read = None;
        for chain in &chains {
            for &(n, clearance) in chain {
                let g = self.find_at(who, Verb::Read, n, clearance)?.ok_or(Error::Denied)?;
                // A field-restricted reader could otherwise republish the
                // hidden fields through an edit of its own.
                if g.fields.is_some() {
                    return Err(Error::Denied);
                }
                if n == id {
                    read = Some(g.id);
                }
            }
        }
        let write = match into {
            Some(t) => Some(self.find_write(who, t)?.ok_or(Error::Denied)?.id),
            None => None,
        };
        Ok(Authority {
            edit: Some(edit.id),
            read,
            write,
        })
    }
    fn authority_text(&self, a: &Authority) -> Result<String> {
        let mut parts = Vec::new();
        for (verb, id) in [("edit", a.edit), ("read", a.read), ("write", a.write)] {
            if let Some(id) = id {
                let issuer = self
                    .db
                    .query_row("SELECT issuer FROM grants WHERE id=?", [id], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                    .unwrap_or_default();
                parts.push(format!("{verb}={id}@{issuer}"));
            }
        }
        Ok(if parts.is_empty() {
            "host".into()
        } else {
            parts.join(";")
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn publish(
        &mut self,
        id: i64,
        into: Option<i64>,
        items: &[Value],
        who: &Principal,
        authority: &Authority,
        kind: &str,
        pos: Option<usize>,
        part: Option<usize>,
        ops: &[Op],
        classes_override: Option<u16>,
        item_labels: Option<&[ContentClass]>,
    ) -> Result<i64> {
        validate_pairs(items)?;
        if let Some(labels) = item_labels
            && labels.len() != items.len()
        {
            return Err(Error::Invalid);
        }
        let (_, edited_from, _, _) = self.node_row(id)?;
        let target = self.branch_of(into.unwrap_or(id))?;
        // The result republishes every source item, so it inherits the
        // highest clearance of the lineage it came from.
        let mut chains = vec![self.lineage(id)?];
        if let Some(s) = edited_from {
            chains.push(self.lineage(s)?);
        }
        let inherited_clearance = chains.iter().flatten().map(|&(_, c)| c).max().unwrap_or(0);
        // A host sanitized projection is a fresh low-privilege view: both the
        // category mask and the numeric clearance start at zero. Ordinary edits
        // keep the inherited clearance below (and still inherit every class).
        let clearance = if classes_override.is_some() { 0 } else { inherited_clearance };
        // A normal edit republishes the whole source; it inherits the union
        // of every category on the source lineage (and its edited_from chain).
        // Only the host's explicit project/relabel can clear these bits.
        let mut inherited_classes = 0i64;
        for &(node, _) in chains.iter().flatten() {
            inherited_classes |= self.db.query_row(
                "SELECT content_classes FROM checkpoints WHERE id=?",
                [node],
                |r| r.get::<_, i64>(0),
            )?;
        }
        let label_union = match item_labels {
            Some(labels) => labels.iter().fold(ContentClass::NONE, |acc, label| acc | *label),
            None => ContentClass::NONE,
        };
        let content_classes = classes_override
            .map(i64::from)
            .unwrap_or(inherited_classes | i64::from(label_union.bits()));
        let item_labeled = i64::from(item_labels.is_some());
        let at = (self.clock)();
        let text = self.authority_text(authority)?;
        let ops = serde_json::to_string(ops)?;
        let pos = pos
            .map(i64::try_from)
            .transpose()
            .map_err(|_| Error::Limit)?;
        let part = part
            .map(i64::try_from)
            .transpose()
            .map_err(|_| Error::Limit)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO checkpoints(edited_from,edited_into,catalog,run,trigger_id,turn_no,ring,creator,clearance,content_classes,item_labeled)
             SELECT ?1,?2,catalog,run,trigger_id,turn_no,ring,?3,?4,?5,?6 FROM checkpoints WHERE id=?1",
            params![id, target, who.id, clearance, content_classes, item_labeled],
        )?;
        let child = tx.last_insert_rowid();
        segment(&tx, child, items)?;
        if let Some(labels) = item_labels {
            for (pos, label) in labels.iter().enumerate() {
                tx.execute(
                    "INSERT INTO item_content_labels(node,pos,content_classes) VALUES(?,?,?)",
                    params![child, i64::try_from(pos).map_err(|_| Error::Limit)?, i64::from(label.bits())],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO edit_index(node,source,target,kind,pos,part,ops,actor,authority,edit_grant,read_grant,write_grant,at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                child,
                id,
                target,
                kind,
                pos,
                part,
                ops,
                who.id,
                text,
                authority.edit,
                authority.read,
                authority.write,
                at
            ],
        )?;
        if let Some(edit) = authority.edit {
            // The creator may read and refine what it published. Both grants
            // disappear together with the edit grant they derive from.
            for verb in [Verb::Read, Verb::Edit] {
                tx.execute(
                    "INSERT INTO grants(holder,verb,scope,node,issuer,derived_from,at) VALUES(?,?,'node',?,?,?,?)",
                    params![who.id, verb.name(), child, who.id, edit, at],
                )?;
            }
        }
        if let Some(after) = classes_override {
            let after = i64::from(after);
            tx.execute(
                "INSERT INTO content_label_audit(node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at)
                 VALUES(?,?,?,?,?,?,'projection',?)",
                params![child, inherited_classes, 0i64, inherited_classes & !after, after, who.id, at],
            )?;
        }
        bump_item_label_revision(&tx)?;
        tx.commit()?;
        Ok(child)
    }

    /// Host-only. `fields` narrows a read grant to the listed top-level item
    /// keys. Returns the id of an identical existing grant when there is one.
    pub fn grant(
        &mut self,
        issuer: &Principal,
        holder: &str,
        verb: Verb,
        scope: Scope,
        node: i64,
        fields: Option<&[&str]>,
    ) -> Result<i64> {
        if !issuer.is_host() {
            return Err(Error::Protected);
        }
        if holder.is_empty() || holder == "host" {
            return Err(Error::Invalid);
        }
        let (scope, node) = self.resolve_grant_scope(verb, scope, node)?;
        let fields_text = match (verb, fields) {
            (_, None) => None,
            (Verb::Read, Some(keys)) if !keys.is_empty() && keys.iter().all(|k| !k.is_empty()) => {
                // Legacy v1: raw JSON array of literal top-level keys, byte order preserved.
                Some(serde_json::to_string(keys)?)
            }
            _ => return Err(Error::Invalid),
        };
        self.grant_with_fields_text(issuer, holder, verb, scope, node, fields_text)
    }

    /// Host-only read-only nested field path grant (PHASE142 Candidate3).
    /// Paths use dotted literal object segments with \. and \\ escapes only;
    /// exact Unicode, no wildcard/array/normalization semantics. Stored as
    /// canonical tagged v2 JSON in existing grants.fields TEXT, never DDL.
    /// Legacy grant(...) above never parses dots and keeps v1 bytes unchanged.
    pub fn grant_paths(
        &mut self,
        issuer: &Principal,
        holder: &str,
        verb: Verb,
        scope: Scope,
        node: i64,
        paths: &[&str],
    ) -> Result<i64> {
        if !issuer.is_host() {
            return Err(Error::Protected);
        }
        if holder.is_empty() || holder == "host" || verb != Verb::Read {
            return Err(Error::Invalid);
        }
        let (scope, node) = self.resolve_grant_scope(verb, scope, node)?;
        let access = FieldAccess::from_host_paths(paths).map_err(|_| Error::Invalid)?;
        let fields_text = Some(access.encode_stored());
        self.grant_with_fields_text(issuer, holder, verb, scope, node, fields_text)
    }

    fn resolve_grant_scope(&self, verb: Verb, scope: Scope, node: i64) -> Result<(Scope, i64)> {
        match scope {
            Scope::Node if verb == Verb::Write => Ok((Scope::Branch, self.branch_of(node)?)),
            Scope::Node => Ok((Scope::Node, self.branch_of(node).map(|_| node)?)),
            Scope::Branch => Ok((Scope::Branch, self.branch_of(node)?)),
        }
    }

    fn grant_with_fields_text(
        &mut self,
        issuer: &Principal,
        holder: &str,
        verb: Verb,
        scope: Scope,
        node: i64,
        fields: Option<String>,
    ) -> Result<i64> {
        let at = (self.clock)();
        // The sidecar journal is an independent source of pending revocations.
        // A corrupt journal fails the grant closed instead of guessing.
        let mut journal_blocked = HashSet::new();
        for entry in self.read_journal()?.unwrap_or_default() {
            // Only a sidecar entry whose fingerprint still names the live row
            // blocks dedup/grant; stale entries for deleted predecessors do not.
            if self.grant_row(entry.grant_id)?.is_some_and(|row| entry.matches_row(&row)) {
                journal_blocked.insert(entry.grant_id);
            }
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Identical live grants still share one row. A row whose revocation
        // is pending (durably, in this host's fail-closed set) is not an
        // interchangeable source: a fresh grant must get a new id and must
        // not inherit, or revive, the revoked row.
        let blocked = self.pending_reads.ids();
        let mut same = tx.prepare_cached(
            "SELECT id FROM grants WHERE holder=?1 AND verb=?2 AND scope=?3 AND node=?4 AND fields IS ?5
               AND NOT EXISTS (SELECT 1 FROM grant_revocations r WHERE r.grant_id = grants.id)
             ORDER BY id",
        )?;
        let same_ids: Vec<i64> = same
            .query_map(
                params![holder, verb.name(), scope.name(), node, fields],
                |r| r.get::<_, i64>(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        drop(same);
        if let Some(id) = same_ids
            .into_iter()
            .find(|id| !blocked.contains(id) && !journal_blocked.contains(id))
        {
            return Ok(id);
        }
        tx.execute(
            "INSERT INTO grants(holder,verb,scope,node,fields,issuer,at) VALUES(?,?,?,?,?,?,?)",
            params![
                holder,
                verb.name(),
                scope.name(),
                node,
                fields,
                issuer.id,
                at
            ],
        )?;
        let id = tx.last_insert_rowid();
        // A brand-new row can reuse a deleted id; any older intent for that
        // id belonged to the row before it and must not poison this grant.
        tx.execute("DELETE FROM grant_revocations WHERE grant_id=?1", [id])?;
        tx.commit()?;
        self.pending_reads.forget(id);
        if self.journal.is_some() {
            // A brand-new row reused an integer primary key: any sidecar intent
            // for that id belonged to the deleted predecessor, never to this
            // grant. Clearing it keeps the new row authorized.
            self.journal_remove_ids(&[id])?;
        }
        Ok(id)
    }
    /// Host-only. Grants derived from the removed one disappear with it.
    /// Nothing already published is rolled back. This public entry point now
    /// uses the same durable revocation intent as the Host reconciliation: the
    /// sidecar journal is written and fsync'ed before the main DELETE, and
    /// derived descendant rows are covered by the intent closure.
    pub fn revoke_grant(&mut self, caller: &Principal, id: i64) -> Result<bool> {
        if !caller.is_host() {
            return Err(Error::Protected);
        }
        self.revoke_grant_with_intent(id)
    }
    pub fn grants_of(&self, holder: &str) -> Result<Vec<Grant>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants WHERE holder=?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([holder], grant_row_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(decode_grant).collect()
    }
    /// Live grants of one holder, excluding records whose revocation is
    /// pending (the durable intent may outlive a failed DELETE). Read-only.
    pub fn live_grants_of(&self, holder: &str) -> Result<Vec<Grant>> {
        let revoked = self.revoked_grant_ids()?;
        Ok(self.grants_of(holder)?.into_iter().filter(|grant| !revoked.contains(&grant.id)).collect())
    }
    /// All live grants. Intended for the trusted host provenance surface only;
    /// it is never reachable from model SQL.
    pub fn all_live_grants(&self) -> Result<Vec<Grant>> {
        let revoked = self.revoked_grant_ids()?;
        let mut stmt = self.db.prepare_cached(
            "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], grant_row_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let live: Vec<Grant> = rows.into_iter().map(decode_grant).collect::<Result<Vec<_>>>()?;
        Ok(live.into_iter().filter(|grant| !revoked.contains(&grant.id)).collect())
    }
    /// Host-only. Labels are audit data; clearance also gates every non-host
    /// access to the node.
    pub fn label(&mut self, id: i64, creator: Option<&str>, clearance: Option<u8>) -> Result<()> {
        if creator.is_some_and(str::is_empty) {
            return Err(Error::Invalid);
        }
        let changed = self.db.execute(
            "UPDATE checkpoints SET creator=COALESCE(?2,creator), clearance=COALESCE(?3,clearance) WHERE id=?1",
            params![id, creator, clearance.map(i64::from)],
        )?;
        if changed == 0 {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    /// Host-only semantic category labels. `add` sets bits; `remove` clears
    /// bits (remove wins if both name the same bit). Every successful call
    /// writes a durable audit row in the same transaction; ordinary
    /// Ring0/Ring1 principals and model tools are refused.
    pub fn label_content(
        &mut self,
        who: &Principal,
        id: i64,
        add: ContentClass,
        remove: ContentClass,
    ) -> Result<()> {
        if !who.is_host() {
            return Err(Error::Protected);
        }
        // Fail closed on incomplete explicit item labels before any mutation:
        // marker=1 with missing rows must never be interpreted as all-public.
        let item_count = self.load(id)?.items().count();
        let _ = self.item_label_vector(id, item_count)?;
        let before = self
            .db
            .query_row("SELECT content_classes FROM checkpoints WHERE id=?", [id], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .ok_or(Error::Invalid)?;
        let requested = i64::from(((before as u16) | add.bits()) & !remove.bits());
        let at = (self.clock)();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Explicit per-item labels are a lower bound of the node union. A host
        // cannot lower a node below a category still carried by one of its
        // items; it must first clear that item label and then relabel the node.
        let item_required = item_label_union(&tx, id)?;
        let after = requested | item_required;
        tx.execute(
            "UPDATE checkpoints SET content_classes=?1 WHERE id=?2",
            params![after, id],
        )?;
        tx.execute(
            "INSERT INTO content_label_audit(node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at)
             VALUES(?,?,?,?,?,?,'label',?)",
            params![id, before, i64::from(add.bits()), i64::from(remove.bits()), after, who.id, at],
        )?;
        bump_item_label_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// The host audit trail for content-label changes and projections, oldest
    /// first. It is not part of the restricted model SQL surface.
    pub fn content_label_audit(&self) -> Result<Vec<ContentLabelAudit>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id,node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at
             FROM content_label_audit ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ContentLabelAudit {
                id: r.get(0)?,
                node: r.get(1)?,
                before: ContentClass::from_bits(r.get::<_, i64>(2)? as u16),
                added: ContentClass::from_bits(r.get::<_, i64>(3)? as u16),
                removed: ContentClass::from_bits(r.get::<_, i64>(4)? as u16),
                after: ContentClass::from_bits(r.get::<_, i64>(5)? as u16),
                actor: r.get(6)?,
                kind: r.get(7)?,
                at: r.get(8)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Host-only explicit per-item category label. `pos` indexes the logical
    /// items of the reconstructed node view. The node must be a leaf (no
    /// descendants that would already have copied unlabeled items); otherwise
    /// the call is refused. Adding a bit monotonically raises the node union;
    /// removing an item bit never lowers that union automatically. Every call
    /// writes an `item_content_label_audit` row in the same transaction.
    pub fn label_item(
        &mut self,
        who: &Principal,
        node: i64,
        pos: usize,
        add: ContentClass,
        remove: ContentClass,
    ) -> Result<ItemLabelAudit> {
        if !who.is_host() { return Err(Error::Protected); }
        let item_count = self.load(node)?.items().count();
        if pos >= item_count { return Err(Error::Invalid); }
        let at = (self.clock)();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let descendant: Option<i64> = tx.query_row(
            "SELECT 1 FROM checkpoints WHERE parent=?1 OR edited_from=?1 OR edited_into=?1 LIMIT 1",
            [node], |r| r.get(0),
        ).optional()?;
        if descendant.is_some() { return Err(Error::Invalid); }
        // First explicit label on this view inherits every bit already present
        // on the node into every logical item: a prior node-level SECURITY must
        // never be auto-zeroed into an apparently public item table. Marker
        // item_labeled=1 plus missing rows still fails closed on later reads.
        let (labeled, node_classes): (i64, i64) = tx.query_row(
            "SELECT item_labeled,content_classes FROM checkpoints WHERE id=?", [node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.ok_or(Error::Invalid)?;
        if labeled == 0 {
            // First explicit item label on a view inherits every protection bit
            // already present on the node (for example a prior host
            // label_content(SECURITY)). Existing items are never silently
            // declared public just because the item table had no rows yet.
            for p in 0..item_count {
                tx.execute(
                    "INSERT OR IGNORE INTO item_content_labels(node,pos,content_classes) VALUES(?,?,?)",
                    params![node, i64::try_from(p).map_err(|_| Error::Limit)?, node_classes],
                )?;
            }
            tx.execute("UPDATE checkpoints SET item_labeled=1 WHERE id=?", [node])?;
        }
        let before: i64 = tx.query_row(
            "SELECT content_classes FROM item_content_labels WHERE node=? AND pos=?",
            params![node, i64::try_from(pos).map_err(|_| Error::Limit)?], |r| r.get(0),
        ).optional()?.ok_or(Error::Invalid)?;
        let desired = ((before as u16) | add.bits()) & !remove.bits();
        let after = i64::from(desired);
        let added = i64::from(desired & !(before as u16));
        let removed = i64::from((before as u16) & !desired);
        tx.execute(
            "UPDATE item_content_labels SET content_classes=?1 WHERE node=?2 AND pos=?3",
            params![after, node, i64::try_from(pos).map_err(|_| Error::Limit)?],
        )?;
        tx.execute(
            "INSERT INTO item_content_label_audit(node,pos,before_mask,added_mask,removed_mask,after_mask,actor,kind,at)
             VALUES(?,?,?,?,?,?,?,'label_item',?)",
            params![node, pos as i64, before, added, removed, after, who.id, at],
        )?;
        let audit_id = tx.last_insert_rowid();
        let node_before: i64 = tx.query_row(
            "SELECT content_classes FROM checkpoints WHERE id=?", [node], |r| r.get(0),
        )?;
        let required = item_label_union(&tx, node)?;
        let node_after = node_before | required;
        if node_after != node_before {
            tx.execute(
                "UPDATE checkpoints SET content_classes=?1 WHERE id=?2",
                params![node_after, node],
            )?;
            tx.execute(
                "INSERT INTO content_label_audit(node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at)
                 VALUES(?,?,?,?,?,?, 'item_label', ?)",
                params![node, node_before, node_after & !node_before, 0i64, node_after, who.id, at],
            )?;
        }
        bump_item_label_revision(&tx)?;
        tx.commit()?;
        Ok(ItemLabelAudit {
            id: audit_id, node, pos: pos as i64,
            before: ContentClass::from_bits(before as u16),
            added: ContentClass::from_bits(added as u16),
            removed: ContentClass::from_bits(removed as u16),
            after: ContentClass::from_bits(desired),
            actor: who.id.clone(), kind: "label_item".to_owned(), at,
        })
    }

    /// Host audit trail for explicit item-label changes, oldest first. Not part
    /// of the restricted model SQL surface.
    pub fn item_content_label_audit(&self) -> Result<Vec<ItemLabelAudit>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id,node,pos,before_mask,added_mask,removed_mask,after_mask,actor,kind,at
             FROM item_content_label_audit ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ItemLabelAudit {
                id: r.get(0)?, node: r.get(1)?, pos: r.get(2)?,
                before: ContentClass::from_bits(r.get::<_, i64>(3)? as u16),
                added: ContentClass::from_bits(r.get::<_, i64>(4)? as u16),
                removed: ContentClass::from_bits(r.get::<_, i64>(5)? as u16),
                after: ContentClass::from_bits(r.get::<_, i64>(6)? as u16),
                actor: r.get(7)?, kind: r.get(8)?, at: r.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Host-only diagnostic: explicit item labels stored on a node view.
    pub fn item_content_labels(&self, node: i64) -> Result<Vec<(usize, ContentClass)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT pos,content_classes FROM item_content_labels WHERE node=? ORDER BY pos",
        )?;
        let rows = stmt.query_map([node], |r| {
            Ok((r.get::<_, i64>(0)? as usize, ContentClass::from_bits(r.get::<_, i64>(1)? as u16)))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// PHASE49: compact durable evidence for the additive item-level privacy
    /// metadata, computed from any connection opened on the archive schema.
    /// Shared by the live Host check and the immutable read-only operator
    /// inspector so digest/count/audit evidence rules cannot drift.
    pub(crate) fn item_label_evidence_from_db(db: &Connection) -> Result<crate::checkpoint::ItemLabelEvidence> {
        let mut bytes: Vec<u8> = Vec::new();
        let mut put = |value: &str| {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        };
        let mut labeled_nodes = 0u64;
        let mut stmt = db.prepare("SELECT id,item_labeled,content_classes,clearance FROM checkpoints WHERE item_labeled != 0 ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            labeled_nodes += 1;
            put("node");
            for i in 0..4 { put(&r.get::<_, i64>(i)?.to_string()); }
        }
        let mut item_rows = 0u64;
        let mut stmt = db.prepare("SELECT node,pos,content_classes FROM item_content_labels ORDER BY node,pos")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            item_rows += 1;
            put("item");
            for i in 0..3 { put(&r.get::<_, i64>(i)?.to_string()); }
        }
        let mut item_audit_max = 0i64;
        let mut stmt = db.prepare("SELECT id,node,pos,before_mask,added_mask,removed_mask,after_mask,actor,kind,at FROM item_content_label_audit ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id:i64 = r.get(0)?; item_audit_max = item_audit_max.max(id);
            put("item_audit"); put(&id.to_string());
            for i in 1..7 { put(&r.get::<_, i64>(i)?.to_string()); }
            for i in 7..9 { put(&r.get::<_, String>(i)?); }
            put(&r.get::<_, i64>(9)?.to_string());
        }
        let mut node_audit_max = 0i64;
        let mut stmt = db.prepare("SELECT id,node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at FROM content_label_audit ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id:i64 = r.get(0)?; node_audit_max = node_audit_max.max(id);
            put("node_audit"); put(&id.to_string());
            for i in 1..6 { put(&r.get::<_, i64>(i)?.to_string()); }
            for i in 6..8 { put(&r.get::<_, String>(i)?); }
            put(&r.get::<_, i64>(8)?.to_string());
        }
        let revision: i64 = db.query_row("SELECT revision FROM item_label_revision WHERE id=1", [], |r| r.get(0))?;
        if revision < 0 { return Err(Error::Invalid); }
        let digest = crate::checkpoint::hex_bytes(&crate::native::sha256(&bytes));
        Ok(crate::checkpoint::ItemLabelEvidence {
            revision: revision as u64, item_audit_max: item_audit_max as u64, node_audit_max: node_audit_max as u64,
            labeled_nodes, item_rows, digest,
        })
    }
    /// PHASE49: compact durable evidence for the additive item-level privacy
    /// metadata. The archive DB remains the authority; checkpoint JSON stores
    /// only this digest/counts. The revision is the single persistent monotonic
    /// item_label_revision bumped by every evidence-changing transaction; a
    /// same-revision state must match the digest exactly, while a newer revision
    /// is allowed (labels/edits after the last checkpoint are durable too).
    pub fn item_label_evidence(&self) -> Result<crate::checkpoint::ItemLabelEvidence> {
        Self::item_label_evidence_from_db(&self.db)
    }

    /// Logical item labels for a node view. Fail closed when the write marker
    /// says explicit labels existed but rows are missing (for example a
    /// rolled-back database that dropped the additive table while keeping the
    /// checkpoint column).
    fn item_label_vector(&self, node: i64, len: usize) -> Result<Vec<ContentClass>> {
        let labeled: i64 = self.db.query_row(
            "SELECT item_labeled FROM checkpoints WHERE id=?", [node], |r| r.get(0),
        ).optional()?.ok_or(Error::Invalid)?;
        let mut out = vec![ContentClass::NONE; len];
        let rows = self.item_content_labels(node)?;
        if labeled == 0 {
            if !rows.is_empty() { return Err(Error::Invalid); }
            return Ok(out);
        }
        let mut seen = vec![false; len];
        for (pos, label) in rows {
            if pos >= len || seen[pos] { return Err(Error::Invalid); }
            seen[pos] = true;
            out[pos] = label;
        }
        if !seen.into_iter().all(|s| s) { return Err(Error::Invalid); }
        Ok(out)
    }

    /// Nodes `who` may reach with `verb`, each with the fields it may see.
    /// `None` means every field.
    fn cover(&self, who: &Principal, verb: Verb) -> Result<HashMap<i64, Option<FieldAccess>>> {
        let mut map: HashMap<i64, Option<FieldAccess>> = HashMap::new();
        if who.is_host() {
            let mut stmt = self.db.prepare_cached("SELECT id FROM checkpoints")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                map.insert(r.get(0)?, None);
            }
            return Ok(map);
        }
        // Rows whose revocation is pending (in memory or durably recorded)
        // contribute nothing. The holder's other, unrevoked grants still do:
        // a failed DELETE must not silently close unrelated branches or a
        // second live source that was never withdrawn.
        let revoked = self.revoked_grant_ids()?;
        let mut branch = self.db.prepare_cached(
            "WITH RECURSIVE down(id,root) AS (
             SELECT ?1,?1 UNION
             SELECT c.id,d.root FROM down d JOIN checkpoints c ON c.parent=d.id UNION
             SELECT c.id,d.root FROM down d JOIN checkpoints c ON c.edited_into=d.id)
             SELECT d.id,c.clearance,c.content_classes FROM down d JOIN checkpoints c ON c.id=d.id",
        )?;
        for g in self
            .grants_of(&who.id)?
            .into_iter()
            .filter(|g| g.verb == verb && !revoked.contains(&g.id))
        {
            let nodes: Vec<(i64, i64, i64)> = if g.scope == Scope::Node {
                let classes: i64 = self.db.query_row(
                    "SELECT content_classes FROM checkpoints WHERE id=?",
                    [g.node],
                    |r| r.get(0),
                )?;
                vec![(g.node, self.node_row(g.node)?.3, classes)]
            } else {
                branch
                    .query_map([g.node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (n, clearance, classes) in nodes {
                if clearance > i64::from(who.clearance)
                    || (classes as u16) & !who.allowed_classes.bits() != 0
                {
                    continue;
                }
                let entry = map.entry(n).or_insert_with(|| Some(FieldAccess::legacy(Vec::new())));
                match (&g.fields, entry) {
                    (None, e) => *e = None,
                    (Some(access), Some(seen)) => seen.union_with(access),
                    (Some(_), None) => {}
                }
            }
        }
        Ok(map)
    }
    /// Every node `who` may reach with `verb`, ascending.
    pub fn authorized(&self, who: &Principal, verb: Verb) -> Result<Vec<i64>> {
        let mut ids: Vec<_> = self.cover(who, verb)?.into_keys().collect();
        ids.sort_unstable();
        Ok(ids)
    }
    /// Order-stable digest of every committed row, for audit and for proving
    /// that a rejected operation left the archive untouched.
    pub fn digest(&self) -> Result<u64> {
        use rusqlite::types::ValueRef;
        let mut h = DefaultHasher::new();
        for (sql, cols) in [
            (
                "SELECT id,parent,edited_from,edited_into,catalog,run,trigger_id,turn_no,ring,creator,clearance,content_classes,item_labeled,created FROM checkpoints ORDER BY id",
                14usize,
            ),
            (
                "SELECT cp,pos,body FROM segments JOIN payloads ON payloads.id=segments.payload ORDER BY cp,pos",
                3,
            ),
            ("SELECT id,bucket,body FROM payloads ORDER BY id", 3),
            (
                "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants ORDER BY id",
                9,
            ),
            (
                "SELECT id,node,source,target,kind,pos,part,ops,actor,authority,edit_grant,read_grant,write_grant,at FROM edit_index ORDER BY id",
                14,
            ),
            (
                "SELECT id,node,before_mask,added_mask,removed_mask,after_mask,actor,kind,at FROM content_label_audit ORDER BY id",
                9,
            ),
            (
                "SELECT node,pos,content_classes FROM item_content_labels ORDER BY node,pos",
                3,
            ),
            (
                "SELECT id,node,pos,before_mask,added_mask,removed_mask,after_mask,actor,kind,at FROM item_content_label_audit ORDER BY id",
                10,
            ),
            ("SELECT id,revision FROM item_label_revision ORDER BY id", 2),
        ] {
            let mut stmt = self.db.prepare_cached(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                for i in 0..cols {
                    let v = match r.get_ref(i)? {
                        ValueRef::Null => String::new(),
                        ValueRef::Integer(x) => x.to_string(),
                        ValueRef::Real(x) => x.to_string(),
                        ValueRef::Text(s) => String::from_utf8_lossy(s).into_owned(),
                        ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                    };
                    v.hash(&mut h);
                }
            }
        }
        Ok(h.finish())
    }
}

/// What the archive records about one checkpoint. A host that lets a caller
/// start a round from a node reads this before it reads any item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    /// The node whose delta comes before this one, if any.
    pub parent: Option<i64>,
    /// The node this one is an edit of, if any.
    pub edited_from: Option<i64>,
    /// The branch an edit was filed into.
    pub edited_into: Option<i64>,
    /// The Trigger whose round committed the node.
    pub trigger: Option<String>,
    /// The Ring that round ran in. `None` for a node the host saved itself.
    pub ring: Option<Ring>,
    /// Highest clearance the items of the node are labelled with.
    pub clearance: i64,
    /// Host-assigned semantic content categories of this node.
    pub content_classes: ContentClass,
}

/// One durable host audit row: explicit category relabel or sanitized
/// projection. `before_mask` is the inherited mask, `after_mask` the stored
/// result; label rows also retain the requested add/remove masks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLabelAudit {
    pub id: i64,
    pub node: i64,
    pub before: ContentClass,
    pub added: ContentClass,
    pub removed: ContentClass,
    pub after: ContentClass,
    pub actor: String,
    pub kind: String,
    pub at: i64,
}

/// One durable host-only per-item label change. `pos` is the zero-based logical
/// item index in the node's reconstructed view (root-first, like `load`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLabelAudit {
    pub id: i64,
    pub node: i64,
    pub pos: i64,
    pub before: ContentClass,
    pub added: ContentClass,
    pub removed: ContentClass,
    pub after: ContentClass,
    pub actor: String,
    pub kind: String,
    pub at: i64,
}

/// Read-only provenance of one archive node. This is metadata only: no item
/// body, replacement text or configuration value is carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeTrace {
    pub id: i64,
    pub parent: Option<i64>,
    pub edited_from: Option<i64>,
    pub edited_into: Option<i64>,
    pub trigger: Option<String>,
    pub ring: Option<Ring>,
    pub creator: Option<String>,
    pub clearance: i64,
    pub created: i64,
    /// Structural prefix chain, root first, the node itself last.
    pub lineage: Vec<i64>,
}

impl Archive {
    /// Identity of this archive: the key stamped on every point it saved.
    /// A reader matches it against the ids on a point to tell which archive
    /// the point's nodes live in.
    pub fn key(&self) -> [u8; 16] {
        self.key
    }
    /// Node id stamped on `point` by this archive, if its writes are visible.
    pub fn node_of_point(&self, point: &CachePoint) -> Option<i64> {
        node_of(point, &self.key)
    }
    /// The inherited provenance of `id` that any republishing/derived node
    /// must carry: content classes are the union and clearance the maximum over
    /// the structural parent lineage plus the `edited_from` source lineage when
    /// `id` is an edit node. This is the same rule `publish` applies on edits;
    /// budget-trimmed synthetic roots use it before they are first saved.
    pub fn content_provenance(&self, id: i64) -> Result<(ContentClass, i64)> {
        let (_, edited_from, _, _) = self.node_row(id)?;
        let mut chains = vec![self.lineage(id)?];
        if let Some(source) = edited_from {
            chains.push(self.lineage(source)?);
        }
        let mut classes = ContentClass::NONE;
        let mut clearance = 0i64;
        for &(node, source_clearance) in chains.iter().flatten() {
            clearance = clearance.max(source_clearance);
            let bits: i64 = self.db.query_row(
                "SELECT content_classes FROM checkpoints WHERE id=?",
                [node],
                |r| r.get(0),
            )?;
            classes = classes | ContentClass::from_bits(bits as u16);
        }
        Ok((classes, clearance))
    }
    /// Recovery compares the entire committed archive, including nodes with
    /// no live Trigger head. A scoped projection with no nodes is empty.
    pub(crate) fn durable_node_max_from_db(db: &Connection) -> Result<i64> {
        Ok(db.query_row("SELECT COALESCE(MAX(id),0) FROM checkpoints", [], |r| r.get(0))?)
    }

    pub(crate) fn durable_node_max(&self) -> Result<i64> {
        Self::durable_node_max_from_db(&self.db)
    }

    /// The record of one node. `None` when the archive has no such node.
    pub fn node(&self, id: i64) -> Result<Option<NodeInfo>> {
        self.db
            .query_row(
                "SELECT parent,edited_from,edited_into,trigger_id,ring,clearance,content_classes FROM checkpoints WHERE id=?",
                [id],
                |r| {
                    Ok(NodeInfo {
                        parent: r.get(0)?,
                        edited_from: r.get(1)?,
                        edited_into: r.get(2)?,
                        trigger: r.get(3)?,
                        ring: r.get::<_, Option<i64>>(4)?.map(|ring| match ring {
                            0 => Ring::System,
                            1 => Ring::Supervisor,
                            _ => Ring::Reactor,
                        }),
                        clearance: r.get(5)?,
                        content_classes: ContentClass::from_bits(r.get::<_, i64>(6)? as u16),
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
    /// Read-only provenance metadata for `who`. A missing node and a node the
    /// caller may not read without field restriction are both `Ok(None)`, so
    /// a caller cannot distinguish them. No item body or edit text is loaded.
    pub fn trace_node(&self, who: &Principal, id: i64) -> Result<Option<NodeTrace>> {
        if self.node(id)?.is_none() {
            return Ok(None);
        }
        if !self.may_read(who, id)? {
            return Ok(None);
        }
        let row = self
            .db
            .query_row(
                "SELECT parent,edited_from,edited_into,trigger_id,ring,creator,clearance,created FROM checkpoints WHERE id=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((parent, edited_from, edited_into, trigger, ring, creator, clearance, created)) = row else {
            return Ok(None);
        };
        let ring = ring.map(|ring| match ring {
            0 => Ring::System,
            1 => Ring::Supervisor,
            _ => Ring::Reactor,
        });
        let lineage = self.chain(id)?;
        Ok(Some(NodeTrace {
            id,
            parent,
            edited_from,
            edited_into,
            trigger,
            ring,
            creator,
            clearance,
            created,
            lineage,
        }))
    }

    /// The structural prefix chain of a node, root first, the node itself
    /// last. A node without a parent is its own chain.
    pub fn chain(&self, id: i64) -> Result<Vec<i64>> {
        Ok(self.lineage(id)?.into_iter().map(|(id, _)| id).collect())
    }
    /// Whether `who` may read every field of a node: a `node` grant on it or
    /// a `branch` grant covering it, with a clearance at least the node's. A
    /// grant restricted to some fields does not count, because the caller
    /// would receive whole items. The trusted host may read every node that
    /// exists. Nothing is read from the archive and nothing is written.
    pub fn may_read(&self, who: &Principal, id: i64) -> Result<bool> {
        if who.is_host() {
            self.node_row(id)?;
            return Ok(true);
        }
        // Missing and existing-but-unauthorized both answer false for a
        // non-host caller: the error type does not reveal node existence.
        let (_, clearance) = match self.locate(id) {
            Ok(found) => found,
            Err(Error::Invalid) => return Ok(false),
            Err(error) => return Err(error),
        };
        if i64::from(who.clearance) < clearance {
            return Ok(false);
        }
        if !who.is_host() {
            let classes: i64 = self.db.query_row(
                "SELECT content_classes FROM checkpoints WHERE id=?",
                [id],
                |r| r.get(0),
            )?;
            if (classes as u16) & !who.allowed_classes.bits() != 0 {
                return Ok(false);
            }
        }
        Ok(self
            .find_at(who, Verb::Read, id, clearance)?
            .is_some_and(|grant| grant.fields.is_none()))
    }

    /// Whether `who` has complete edit authority on `id` (edit grant, full
    /// read over every source-chain node, class and clearance masks, plus
    /// write on `into` when present). Host is always allowed. Used to make
    /// host diagnostics (stale head, unknown node) uniform NotAuthorized for
    /// callers who could not edit the node anyway.
    pub fn may_edit(&self, who: &Principal, id: i64, into: Option<i64>) -> bool {
        if who.is_host() { return self.node_row(id).is_ok(); }
        self.authorize(who, id, into).is_ok()
    }

    /// Read the complete prefix of `id` on behalf of `who`. Every node of the
    /// parent chain must be readable by that principal (category masks,
    /// clearance and full-field read grants); otherwise a non-host caller gets
    /// the same `Denied` for a missing, unreadable or category-protected node,
    /// so existence and fields do not leak. The trusted host keeps the raw
    /// `load` path for internal work.
    pub fn load_for(&self, who: &Principal, id: i64) -> Result<Arc<CachePoint>> {
        if !who.is_host() {
            let chain = match self.lineage(id) {
                Ok(chain) => chain,
                Err(_) => return Err(Error::Denied),
            };
            for (node, _) in chain {
                match self.may_read(who, node) {
                    Ok(true) => {}
                    _ => return Err(Error::Denied),
                }
            }
        } else if self.node_row(id).is_err() {
            return Err(Error::Invalid);
        }
        self.load(id)
    }
}

fn validate_pairs(items: &[Value]) -> Result<()> {
    crate::prompt::has_complete_tool_pairs(items)
        .then_some(())
        .ok_or(Error::Unpaired)
}

/// A read capability is scoped to the exact *deltas* selected by the host.
/// No attached databases, parent expansion, or archive handle in model SQL.
impl Archive {
    pub fn select(&self, allowed: &[i64], sql: &str, bindings: &[&str]) -> Result<Vec<Vec<Value>>> {
        let scope = allowed.iter().map(|&id| (id, None)).collect();
        self.project(&scope, None, false, sql, bindings)
    }
    /// The same scoped query on behalf of `who`: the scope is whatever `who`
    /// may read and each item is narrowed to the fields it may see. A node or
    /// item outside that scope is absent from the result, never an error.
    pub fn select_as(
        &self,
        who: &Principal,
        sql: &str,
        bindings: &[&str],
    ) -> Result<Vec<Vec<Value>>> {
        let scope = self.cover(who, Verb::Read)?;
        let own = (!who.is_host()).then_some(who.id.as_str());
        self.project(&scope, own, true, sql, bindings)
    }
    /// `own` exposes the caller's own grants; without it the grants table stays
    /// empty so the host-scoped surface does not disclose who else holds
    /// rights. `strict` keeps an index row only when both of its nodes are
    /// readable without field restriction, because the recorded operators can
    /// quote hidden content.
    fn project(
        &self,
        scope: &HashMap<i64, Option<FieldAccess>>,
        own: Option<&str>,
        strict: bool,
        sql: &str,
        bindings: &[&str],
    ) -> Result<Vec<Vec<Value>>> {
        if scope.len() > 4096 || sql.len() > 8192 {
            return Err(Error::Limit);
        }
        let revoked = self.revoked_grant_ids()?;
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA temp_store=MEMORY;
            CREATE TABLE checkpoints(id INTEGER PRIMARY KEY,parent INTEGER,edited_from INTEGER,edited_into INTEGER,run TEXT,trigger_id TEXT,turn_no INTEGER,ring INTEGER,creator TEXT,clearance INTEGER,content_classes INTEGER,created INTEGER);
            CREATE TABLE items(cp INTEGER,pos INTEGER,body TEXT,PRIMARY KEY(cp,pos)) WITHOUT ROWID;
            CREATE TABLE edit_index(id INTEGER PRIMARY KEY,node INTEGER,source INTEGER,target INTEGER,kind TEXT,pos INTEGER,part INTEGER,ops TEXT,actor TEXT,authority TEXT,edit_grant INTEGER,read_grant INTEGER,write_grant INTEGER,at INTEGER);
            CREATE TABLE grants(id INTEGER PRIMARY KEY,holder TEXT,verb TEXT,scope TEXT,node INTEGER,fields TEXT,issuer TEXT,derived_from INTEGER,at INTEGER);")?;
        {
            let tx = db.transaction()?;
            let mut row=self.db.prepare_cached("SELECT parent,edited_from,edited_into,run,trigger_id,turn_no,ring,creator,clearance,content_classes,created FROM checkpoints WHERE id=?")?;
            let mut items = self
                .db
                .prepare_cached("SELECT pos,body FROM items WHERE cp=?")?;
            let mut index = self.db.prepare_cached(
                "SELECT id,node,source,target,kind,pos,part,ops,actor,authority,edit_grant,read_grant,write_grant,at
                 FROM edit_index WHERE node=? ORDER BY id",
            )?;
            let mut on_holder = self.db.prepare_cached(
                "SELECT id,holder,verb,scope,node,fields,issuer,derived_from,at FROM grants WHERE holder=? ORDER BY id",
            )?;
            let mut bytes = 0usize;
            for (&id, fields) in scope {
                let mut rows = row.query([id])?;
                let r = rows.next()?.ok_or(Error::Invalid)?;
                let link = |i: usize| -> rusqlite::Result<_> {
                    Ok(r.get::<_, Option<i64>>(i)?
                        .filter(|p| scope.contains_key(p)))
                };
                tx.execute(
                    "INSERT INTO checkpoints VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        id,
                        link(0)?,
                        link(1)?,
                        link(2)?,
                        r.get_ref(3)?,
                        r.get_ref(4)?,
                        r.get_ref(5)?,
                        r.get_ref(6)?,
                        r.get_ref(7)?,
                        r.get_ref(8)?,
                        r.get_ref(9)?,
                        r.get_ref(10)?
                    ],
                )?;
                let mut parts = items.query([id])?;
                while let Some(v) = parts.next()? {
                    let body = v.get_ref(1)?.as_str().map_err(|_| Error::Invalid)?;
                    bytes += body.len() + 32;
                    if bytes > 16 * 1024 * 1024 {
                        return Err(Error::Limit);
                    }
                    let body = match fields {
                        None => Cow::Borrowed(body),
                        Some(access) => match access.project_json(body)? {
                            Some(kept) => Cow::Owned(kept),
                            None => continue,
                        },
                    };
                    tx.prepare_cached("INSERT INTO items VALUES(?,?,?)")?
                        .execute(params![id, v.get_ref(0)?, body.as_ref()])?;
                }
                let mut edits = index.query([id])?;
                while let Some(e) = edits.next()? {
                    let source = e.get::<_, i64>(2)?;
                    if !scope
                        .get(&source)
                        .is_some_and(|f| !strict || (f.is_none() && fields.is_none()))
                    {
                        continue;
                    }
                    let target = e
                        .get::<_, Option<i64>>(3)?
                        .filter(|t| scope.contains_key(t));
                    tx.execute(
                        "INSERT INTO edit_index VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                        params![
                            e.get_ref(0)?,
                            e.get_ref(1)?,
                            e.get_ref(2)?,
                            target,
                            e.get_ref(4)?,
                            e.get_ref(5)?,
                            e.get_ref(6)?,
                            e.get_ref(7)?,
                            e.get_ref(8)?,
                            e.get_ref(9)?,
                            e.get_ref(10)?,
                            e.get_ref(11)?,
                            e.get_ref(12)?,
                            e.get_ref(13)?
                        ],
                    )?;
                }
            }
            if let Some(holder) = own {
                let mut grants = on_holder.query([holder])?;
                while let Some(g) = grants.next()? {
                    // A pending revocation is already excluded from the
                    // readable scope; its row must not be disclosed as the
                    // caller's grant either.
                    if revoked.contains(&g.get::<_, i64>(0)?) {
                        continue;
                    }
                    tx.execute(
                        "INSERT INTO grants VALUES(?,?,?,?,?,?,?,?,?)",
                        params![
                            g.get_ref(0)?,
                            g.get_ref(1)?,
                            g.get_ref(2)?,
                            g.get_ref(3)?,
                            g.get_ref(4)?,
                            g.get_ref(5)?,
                            g.get_ref(6)?,
                            g.get_ref(7)?,
                            g.get_ref(8)?
                        ],
                    )?;
                }
            }
            tx.commit()?;
        }
        limited_select(&mut db, sql, bindings, 2000)
    }
}

fn limited_select(
    db: &mut Connection,
    sql: &str,
    bindings: &[&str],
    budget: usize,
) -> Result<Vec<Vec<Value>>> {
    use rusqlite::{
        hooks::{AuthAction, AuthContext, Authorization},
        limits::Limit::*,
        types::ValueRef,
    };
    db.execute_batch("PRAGMA query_only=ON")?;
    for (k, n) in [
        (SQLITE_LIMIT_ATTACHED, 0),
        (SQLITE_LIMIT_LENGTH, 1_048_576),
        (SQLITE_LIMIT_COLUMN, 32),
        (SQLITE_LIMIT_EXPR_DEPTH, 40),
        (SQLITE_LIMIT_VARIABLE_NUMBER, 64),
        (SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 512),
        (SQLITE_LIMIT_COMPOUND_SELECT, 10),
        (SQLITE_LIMIT_VDBE_OP, 20000),
    ] {
        db.set_limit(k, n)?;
    }
    db.authorizer(Some(|ctx: AuthContext<'_>| {
        let ok = match ctx.action {
            AuthAction::Select | AuthAction::Recursive => true,
            AuthAction::Read { table_name, .. } => {
                matches!(
                    table_name,
                    "items" | "checkpoints" | "edit_index" | "grants"
                )
            }
            AuthAction::Function { function_name } => matches!(
                function_name.to_ascii_lowercase().as_str(),
                "count"
                    | "min"
                    | "max"
                    | "sum"
                    | "avg"
                    | "length"
                    | "instr"
                    | "substr"
                    | "like"
                    | "glob"
                    | "lower"
                    | "upper"
                    | "coalesce"
                    | "json_extract"
                    | "json_type"
            ),
            _ => false,
        };
        if ok {
            Authorization::Allow
        } else {
            Authorization::Deny
        }
    }))?;
    let mut ticks = 0;
    db.progress_handler(
        1000,
        Some(move || {
            ticks += 1;
            ticks > budget
        }),
    )?;
    let mut stmt = db.prepare(sql)?;
    if !stmt.readonly() {
        return Err(Error::Invalid);
    }
    let cols = stmt.column_count();
    let mut rows = stmt.query(rusqlite::params_from_iter(bindings.iter().copied()))?;
    let mut out = vec![];
    let mut size = 0;
    while let Some(row) = rows.next()? {
        if out.len() >= 512 {
            return Err(Error::Limit);
        }
        let mut fields = Vec::new();
        for i in 0..cols {
            let v = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(x) => json!(x),
                ValueRef::Real(x) => json!(x),
                ValueRef::Text(s) => Value::String(
                    std::str::from_utf8(s)
                        .map_err(|_| Error::Invalid)?
                        .to_owned(),
                ),
                ValueRef::Blob(_) => return Err(Error::Invalid),
            };
            size += v.as_str().map_or(24, str::len);
            if size > 1024 * 1024 {
                return Err(Error::Limit);
            }
            fields.push(v);
        }
        out.push(fields)
    }
    Ok(out)
}

/// Called by the writer thread after a batch commits (or when the writer
/// stops), so an embedder can wake a sleeping host instead of polling. Kept
/// short and outside the progress lock: it is a notification, not a barrier.
pub type WriterNotifier = Arc<dyn Fn() + Send + Sync>;

/// Most points one writer batch takes out of the bounded channel before it
/// commits them together. Together with the channel capacity this bounds how
/// many accepted-but-unstamped points a host may still need to re-enqueue
/// after a failed batch (`WRITE_QUEUE + WRITER_BATCH`).
pub const WRITER_BATCH: usize = 32;

/// A queue has its own ticket sequence even when several writers share an
/// archive. A weak reference keeps the address unique while it is indexed,
/// without retaining a writer thread, connection or progress state.
#[derive(Clone)]
pub(crate) struct WriterQueue(Weak<(Mutex<Progress>, Condvar)>);

impl WriterQueue {
    pub(crate) fn is_live(&self) -> bool {
        self.0.strong_count() != 0
    }
}

impl PartialEq for WriterQueue {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for WriterQueue {}

impl Hash for WriterQueue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().hash(state);
    }
}

/// Bounded handoff. The host decides how to handle an unqueued or failed save.
pub struct Writer {
    key: [u8; 16],
    queue: WriterQueue,
    sender: Option<std::sync::mpsc::SyncSender<Arc<CachePoint>>>,
    thread: Option<std::thread::JoinHandle<Result<usize>>>,
    capacity: usize,
    progress: Arc<(Mutex<Progress>, Condvar)>,
    /// Read by the writer thread after every committed batch and on exit.
    /// Held in a lock only to clone the Arc out before calling it, so a
    /// notifier that changes the slot cannot deadlock the writer, and the
    /// notifier itself runs after the progress lock was released.
    notifier: Arc<Mutex<Option<WriterNotifier>>>,
}
#[derive(Default)]
struct Progress {
    queued: u64,
    done: u64,
    version: i64,
    stopped: bool,
    /// Why the writer thread stopped before draining its queue (SQLite's
    /// message, e.g. "database or disk is full"), for explicit diagnostics.
    failure: Option<String>,
}
impl Writer {
    pub fn start(archive: Archive, capacity: usize) -> Self {
        Self::start_with_notifier(archive, capacity, None)
    }
    /// Start a writer that calls `notifier` after every committed batch and
    /// when its thread exits (queue closed or a batch failed). The host uses
    /// it to wake an idle scheduler loop for SQL change signals instead of
    /// waiting for a periodic recheck.
    pub fn start_with_notifier(mut archive: Archive, capacity: usize, notifier: Option<WriterNotifier>) -> Self {
        let key = archive.key;
        let (sender, rx) = std::sync::mpsc::sync_channel(capacity);
        let progress = Arc::new((Mutex::new(Progress::default()), Condvar::new()));
        let sink = progress.clone();
        let slot: Arc<Mutex<Option<WriterNotifier>>> = Arc::new(Mutex::new(notifier));
        let waker = Arc::clone(&slot);
        let thread = std::thread::spawn(move || {
            let mut count = 0;
            let mut batch = Vec::with_capacity(WRITER_BATCH);
            // Wake every waiter on every exit path, including a panic.
            let _stopped = Stopped(&sink);
            let wake = || {
                let notifier = waker.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(notify) = notifier {
                    notify();
                }
            };
            let outcome = loop {
                let Ok(point) = rx.recv() else {
                    break Ok(count);
                };
                batch.push(point);
                batch.extend(rx.try_iter().take(WRITER_BATCH - 1));
                match archive.save_batch(&batch) {
                    Ok((_, top)) => {
                        count += batch.len();
                        {
                            let mut g = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
                            g.done += batch.len() as u64;
                            g.version = g.version.max(top);
                            sink.1.notify_all();
                        }
                        // Committed and visible: wake the scheduler loop now
                        // that the progress lock is released.
                        wake();
                    }
                    Err(e) => {
                        let message = match &e {
                            Error::Sql(error) => error.to_string(),
                            other => format!("{other:?}"),
                        };
                        sink.0.lock().unwrap_or_else(PoisonError::into_inner).failure =
                            Some(message);
                        break Err(e);
                    }
                }
                batch.clear();
            };
            // A stopped writer (failure or closed queue) also wakes the host:
            // recovery is decided on the host thread, not here. Notify after
            // the Stopped guard so waiters (and the host) see the new state.
            drop(_stopped);
            wake();
            outcome
        });
        Self {
            key,
            queue: WriterQueue(Arc::downgrade(&progress)),
            sender: Some(sender),
            capacity,
            thread: Some(thread),
            progress,
            notifier: slot,
        }
    }
    /// Install or clear the completion notifier of a running writer. Safe to
    /// call from the host thread at any time; the next completion uses it.
    pub fn set_notifier(&self, notifier: Option<WriterNotifier>) {
        *self.notifier.lock().unwrap_or_else(PoisonError::into_inner) = notifier;
    }
    /// Identity of the archive this writer fills. A reader matches it against
    /// the ids stamped on a committed point to confirm that point is visible.
    pub fn key(&self) -> [u8; 16] {
        self.key
    }
    /// Capacity of the bounded handoff channel, also used by [`Writer::has_room`].
    /// The writer thread may hold one [`WRITER_BATCH`] in flight beyond it.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }
    pub(crate) fn queue(&self) -> &WriterQueue {
        &self.queue
    }
    pub fn enqueue(
        &self,
        point: Arc<CachePoint>,
    ) -> std::result::Result<(), std::sync::mpsc::TrySendError<Arc<CachePoint>>> {
        // Counting under the same lock the waiter reads keeps `queued` exact
        // even when the queue is full: a rejected point is never counted.
        let Some(sender) = self.sender.as_ref() else {
            return Err(std::sync::mpsc::TrySendError::Disconnected(point));
        };
        let mut g = self.lock();
        let sent = sender.try_send(point);
        if sent.is_ok() {
            g.queued += 1;
        }
        sent
    }
    /// Recovery-only waiting handoff. Unlike [`Writer::enqueue`], this waits
    /// for bounded-channel room instead of refusing, so a replacement writer
    /// with the fixed channel capacity can accept every point that survived a
    /// failed batch. Only the host's recovery path, which owns the writer
    /// exclusively, calls this; the writer thread frees room as it commits.
    pub(crate) fn enqueue_wait(
        &self,
        point: Arc<CachePoint>,
    ) -> std::result::Result<(), Arc<CachePoint>> {
        let Some(sender) = self.sender.as_ref() else {
            return Err(point);
        };
        // Count before blocking so `queued` never trails `done` if the writer
        // commits immediately; roll back when the closed channel refuses it.
        self.lock().queued += 1;
        match sender.send(point) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.lock().queued -= 1;
                Err(error.0)
            }
        }
    }
    /// Highest node id committed so far. Any other connection sees every
    /// node up to it.
    pub fn visible(&self) -> i64 {
        self.lock().version
    }
    /// Watermark of the writer's two ticket counters: `queued` is how many
    /// points were ever accepted by [`Writer::enqueue`] (the required
    /// watermark v of a query is the value read when the query starts), and
    /// `done` is how many of them a committed batch made visible. A query
    /// whose result is reported as fresh must have been taken when
    /// `done >= required`; [`Writer::visible`] is the highest node id of
    /// those committed points.
    pub fn watermark(&self) -> (u64, u64) {
        let g = self.lock();
        (g.queued, g.done)
    }
    /// The last failure that stopped this writer, if any.
    pub fn failure(&self) -> Option<String> {
        self.lock().failure.clone()
    }
    /// Non-blocking check: every point enqueued before this call has been
    /// committed, or the writer has stopped. A caller that sees this true may
    /// run its barrier immediately without waiting for a new batch.
    pub fn settled(&self) -> bool {
        let g = self.lock();
        g.done >= g.queued || g.stopped
    }
    /// Non-blocking check: the writer stopped before committing every point
    /// it was given. A host may restart it and re-enqueue the uncommitted
    /// points; a failed writer never revives by itself.
    pub fn failed(&self) -> bool {
        let g = self.lock();
        g.stopped && g.done < g.queued
    }
    /// Non-blocking: the writer thread has stopped (failure, panic or closed
    /// channel). A healthy but slow writer is not stopped; hosts use this to
    /// distinguish temporary backpressure from a terminal writer failure.
    pub(crate) fn stopped(&self) -> bool {
        self.lock().stopped
    }
    /// Non-blocking reservation check used before a host commits an
    /// irreversible kernel branch: the writer must still be alive and the
    /// bounded channel must have room for at least one more point.
    pub fn has_room(&self) -> bool {
        let g = self.lock();
        !g.stopped && g.queued.saturating_sub(g.done) < self.capacity as u64
    }
    /// Read-your-writes barrier: returns once every point enqueued before
    /// this call is committed, with the highest committed node id as the
    /// visible version. A writer that failed or unwound reports Unavailable
    /// instead of blocking forever.
    pub fn wait_visible(&self) -> Result<i64> {
        let mut g = self.lock();
        let target = g.queued;
        while g.done < target && !g.stopped {
            g = self
                .progress
                .1
                .wait(g)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if g.done < target {
            return Err(Error::Unavailable);
        }
        Ok(g.version)
    }
    pub fn finish(mut self) -> Result<usize> {
        drop(self.sender.take());
        let Some(thread) = self.thread.take() else {
            return Ok(0);
        };
        thread.join().map_err(|_| Error::Invalid)?
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        // Closing the channel lets the background thread finish its current
        // batch and exit; join so every connection (and temporary-file guard)
        // is released before the owner goes away.
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Marks the writer as stopped on every exit path, including a panic.
struct Stopped<'a>(&'a Arc<(Mutex<Progress>, Condvar)>);
impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        let mut g = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        g.stopped = true;
        self.0.1.notify_all();
    }
}

/// Live SQL reads an approved source's bounded delta window in commit
/// order. IDs here are local revisions, not durable archive IDs.
pub struct SqlProgram {
    db: Connection,
    source: crate::Handle,
    reader: crate::Handle,
    feed: u32,
    sql: String,
    bindings: Vec<String>,
    window: i64,
    revision: i64,
    output: String,
    delivered: String,
    valid: bool,
}

impl SqlProgram {
    /// Trusted registration is a grant to disclose this query's result to
    /// this exact reader generation. No ancestry or disk tables are exposed.
    pub fn new(
        source: crate::Handle,
        reader: crate::Handle,
        feed: u32,
        window: u8,
        sql: &str,
        bindings: Vec<String>,
    ) -> Result<Self> {
        if source.kernel != reader.kernel || !(1..=64).contains(&window) || sql.len() > 8192 {
            return Err(Error::Invalid);
        }
        let db = open_live()?;
        let mut p = Self {
            db,
            source,
            reader,
            feed,
            sql: sql.into(),
            bindings,
            window: window.into(),
            revision: 0,
            output: String::new(),
            delivered: String::new(),
            valid: true,
        };
        p.output = p.evaluate()?;
        p.delivered = p.output.clone();
        Ok(p)
    }
    fn evaluate(&mut self) -> Result<String> {
        evaluate(&mut self.db, &self.sql, &self.bindings, 20, 16384)
    }
    pub fn reader(&self) -> crate::Handle {
        self.reader
    }
    pub fn source(&self) -> crate::Handle {
        self.source
    }
    pub fn feed_id(&self) -> u32 {
        self.feed
    }
    pub fn revision(&self) -> i64 {
        self.revision
    }
    #[cfg(feature = "browser-host")]
    pub(crate) fn acknowledge(&mut self) {
        self.delivered.clone_from(&self.output);
    }
    pub fn changed(&self) -> bool {
        self.valid && self.output != self.delivered
    }
    pub fn revoke(&mut self) {
        self.valid = false;
    }
    /// Exactly one publication per successful source commit, before the
    /// next dispatch. Structural errors invalidate the view instead of
    /// allowing an old result to masquerade as current.
    pub fn publish(&mut self, cp: &CachePoint) -> Result<bool> {
        let (source, turn, ring) = cp.origin.ok_or(Error::Invalid)?;
        if source != self.source || !self.valid {
            return Err(Error::Protected);
        }
        self.valid = false;
        if cp.delta.len() > 256 {
            return Err(Error::Limit);
        }
        let revision = self.revision.checked_add(1).ok_or(Error::Limit)?;
        lift(&mut self.db)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let oldest = revision - self.window;
        if oldest > 0 {
            tx.execute("DELETE FROM items WHERE cp=?", [oldest])?;
            tx.execute("DELETE FROM checkpoints WHERE id=?", [oldest])?;
        }
        tx.execute(
            "INSERT INTO checkpoints VALUES(?,?,?,?)",
            params![
                revision,
                crate::harness::id(source),
                i64::try_from(turn).map_err(|_| Error::Limit)?,
                ring_code(ring)
            ],
        )?;
        let mut bytes = 0;
        for (i, v) in cp.delta.iter().enumerate() {
            let body = v.as_ref().to_string();
            bytes += body.len();
            if bytes > 262144 {
                return Err(Error::Limit);
            }
            tx.prepare_cached("INSERT INTO items VALUES(?,?,?)")?
                .execute(params![revision, i as i64, body])?;
        }
        tx.commit()?;
        self.output = self.evaluate()?;
        self.revision = revision;
        self.valid = true;
        Ok(self.changed())
    }
    pub fn sample(
        &self,
        reader: crate::Handle,
        feed: crate::prompt::Feed,
        min_revision: i64,
    ) -> Option<crate::prompt::Sample> {
        (self.valid
            && reader == self.reader
            && feed.id == self.feed
            && feed.kind == crate::prompt::Kind::Text
            && self.revision >= min_revision)
            .then(|| crate::prompt::Sample::Text(self.output.clone()))
    }
    /// Changes coalesce against the last successfully delivered value.
    /// Caller is a live host-owned Program turn, not the source LLM.
    pub fn signal(
        &mut self,
        k: &mut crate::Kernel,
        caller: &crate::Turn,
        now: u64,
        allow: impl FnOnce(crate::Handle, crate::Handle) -> bool,
        admit: impl FnOnce() -> bool,
    ) -> Option<crate::Turn> {
        if !self.changed()
            || !matches!(
                caller.target(),
                crate::triggers::Target::Program(_) | crate::triggers::Target::Function(_)
            )
            || !k.permits(caller.source(), crate::Rights::RUN | crate::Rights::FIRE)
            || now >= k.lookup(caller.source())?.schedule?.config.expires_us
        {
            return None;
        }
        let t = k.signal(caller, self.reader, now, allow, admit)?;
        self.delivered.clone_from(&self.output);
        Some(t)
    }
}

const LIVE_SCHEMA: &str = "PRAGMA temp_store=MEMORY;
  CREATE TABLE checkpoints(id INTEGER PRIMARY KEY,trigger_id TEXT,turn_no INTEGER,ring INTEGER);
  CREATE TABLE items(cp INTEGER,pos INTEGER,body TEXT,PRIMARY KEY(cp,pos)) WITHOUT ROWID;";

/// One private in-memory window. No other connection, file or Program can read it.
fn open_live() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(LIVE_SCHEMA)?;
    Ok(db)
}

/// Drop the reader restrictions so the window can be written again.
fn lift(db: &mut Connection) -> Result<()> {
    db.progress_handler(0, None::<fn() -> bool>)?;
    db.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>)?;
    db.execute_batch("PRAGMA query_only=OFF")?;
    Ok(())
}

/// Run the restricted read-only query and render its rows as JSON text.
fn evaluate(
    db: &mut Connection,
    sql: &str,
    bindings: &[String],
    steps: usize,
    output_bytes: usize,
) -> Result<String> {
    let params: Vec<_> = bindings.iter().map(String::as_str).collect();
    let rows = limited_select(db, sql, &params, steps)?;
    let text = serde_json::to_string(&rows)?;
    if text.len() > output_bytes {
        return Err(Error::Limit);
    }
    Ok(text)
}

fn ring_code(ring: Ring) -> i64 {
    match ring {
        Ring::System => 0,
        Ring::Supervisor => 1,
        Ring::Reactor => 2,
    }
}

fn describe(e: &Error) -> String {
    match e {
        Error::Sql(e) => format!("sql: {e}"),
        Error::Json(e) => format!("json: {e}"),
        Error::Io(e) => format!("revocation journal: {e}"),
        Error::Invalid => "invalid query".to_owned(),
        Error::Protected => "protected".to_owned(),
        Error::Unpaired => "unpaired".to_owned(),
        Error::Limit => "budget exceeded".to_owned(),
        Error::Denied => "denied".to_owned(),
        Error::Unavailable => "unavailable".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Dynamic SQL Programs
// ---------------------------------------------------------------------------
//
// `SqlProgram` is one host-approved query fixed at construction. The registry
// lets a Trigger register queries while the kernel runs: the source is a
// mutable reference, every Program owns an isolated window and budget, updates
// run at scheduling points instead of on the commit path, and a failed query
// keeps its last successful result. The host still owns authorization: it
// supplies the ACL and finishes or fails every turn the kernel issues.

/// A Trigger reference that may outlive one incarnation of its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TriggerRef {
    kernel: u64,
    slot: usize,
    generation: u64,
    follow: bool,
}

impl TriggerRef {
    /// Pins exactly the generation `h` names.
    pub fn exact(h: crate::Handle) -> Self {
        Self {
            kernel: h.kernel,
            slot: h.slot,
            generation: h.generation,
            follow: false,
        }
    }
    /// Follows whatever generation currently occupies the slot of `h`.
    pub fn following(h: crate::Handle) -> Self {
        Self {
            kernel: h.kernel,
            slot: h.slot,
            generation: h.generation,
            follow: true,
        }
    }
    /// The generation this reference was made against.
    pub fn handle(&self) -> crate::Handle {
        crate::Handle {
            kernel: self.kernel,
            slot: self.slot,
            generation: self.generation,
        }
    }
    /// Whether the reference moves to a new generation of the slot.
    pub fn follows(&self) -> bool {
        self.follow
    }
    /// The live generation in `k`. `None` for another kernel, a vacant slot,
    /// or a pinned generation that is gone.
    pub fn resolve(&self, k: &crate::Kernel) -> Option<crate::Handle> {
        if k.id != self.kernel {
            return None;
        }
        if !self.follow {
            return k.lookup(self.handle()).map(|_| self.handle());
        }
        let s = k.slots.get(self.slot)?;
        (s.state != crate::State::Vacant).then_some(crate::Handle {
            kernel: k.id,
            slot: self.slot,
            generation: s.generation,
        })
    }
    fn matches(&self, h: crate::Handle) -> bool {
        self.kernel == h.kernel
            && self.slot == h.slot
            && (self.follow || self.generation == h.generation)
    }
}

/// Who a registration belongs to. The host is the authorization root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    Host,
    Trigger(crate::Handle),
}

/// What a registration asks of a Trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// Read the Trigger's committed deltas.
    Read,
    /// Wake the Trigger through the kernel signal path.
    Signal,
    /// Inject text into the Trigger's prompt.
    Text,
}

/// Host ACL: may `owner` exercise `access` on `target`?
pub type Acl = Arc<dyn Fn(crate::Handle, crate::Handle, Access) -> bool + Send + Sync>;

fn allowed(acl: &Acl, owner: Owner, target: crate::Handle, access: Access) -> bool {
    match owner {
        Owner::Host => true,
        Owner::Trigger(h) => (acl)(h, target, access),
    }
}

/// Why a registration, a rebind or a revocation was refused. Nothing is
/// recorded when one of these is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    /// The owner may not read the source Trigger.
    SourceUnreadable,
    /// The owner may not signal or inject text into a consumer Trigger.
    ConsumerDenied,
    /// The query is not an allowed read-only SELECT, or fails on an empty window.
    Query(String),
    /// A window, query, consumer or Program limit was exceeded.
    Limit,
    /// The registration is malformed.
    Invalid,
    /// The caller does not own this registration.
    NotOwner,
    /// The Program is disabled; revoke it and register again.
    Disabled,
    /// No such registration.
    Unknown,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceUnreadable => f.write_str("the owner may not read the source Trigger"),
            Self::ConsumerDenied => {
                f.write_str("the owner may not signal or inject text into a consumer Trigger")
            }
            Self::Query(reason) => {
                write!(f, "the query is not an allowed read-only SELECT: {reason}")
            }
            Self::Limit => f.write_str("a window, query, consumer or Program limit was exceeded"),
            Self::Invalid => f.write_str("the registration is malformed"),
            Self::NotOwner => f.write_str("the caller does not own this registration"),
            Self::Disabled => f.write_str("the Program is disabled; revoke it and register again"),
            Self::Unknown => f.write_str("no such registration"),
        }
    }
}
impl std::error::Error for Reject {}

/// Registration handle. Ids are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SqlId(pub u64);

/// The commit a result was computed at. A new source generation restarts the
/// revision, so versions of different generations are never comparable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SqlVersion {
    pub generation: u64,
    pub revision: u64,
}

/// One authorized reader of a Program's result. Every way it declares needs
/// the matching right of the owner on that Trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Consumer {
    /// Trigger that receives the result; follows its slot's generation.
    pub trigger: TriggerRef,
    /// Text Feed the result is injected into; `None` for no injection.
    pub feed: Option<u32>,
    /// Wake the Trigger through the kernel signal path when the result changes.
    pub signal: bool,
}

impl Consumer {
    /// Woken by a signal only.
    pub fn signal(trigger: TriggerRef) -> Self {
        Self {
            trigger,
            feed: None,
            signal: true,
        }
    }
    /// Reads the result as text only.
    pub fn text(trigger: TriggerRef, feed: u32) -> Self {
        Self {
            trigger,
            feed: Some(feed),
            signal: false,
        }
    }
    /// Both.
    pub fn both(trigger: TriggerRef, feed: u32) -> Self {
        Self {
            trigger,
            feed: Some(feed),
            signal: true,
        }
    }
}

/// Budgets of one registry. A host may tighten any of them; a larger value is
/// clamped to [`Limits::MAX`] when the registry is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest window, in commits.
    pub window_max: u32,
    /// Largest query text, in bytes.
    pub sql_bytes: usize,
    /// Largest result text, in bytes.
    pub output_bytes: usize,
    /// Largest number of items in one commit.
    pub delta_items: usize,
    /// Largest serialized size of one commit, in bytes.
    pub delta_bytes: usize,
    /// Progress callbacks one query may take; one callback is 1000 VM instructions.
    pub steps: usize,
    /// Largest number of commits awaiting a scheduling point, per Program.
    pub backlog: usize,
    /// Largest number of consumers per Program.
    pub consumers: usize,
    /// Largest number of live registrations.
    pub programs: usize,
    /// Consecutive failed updates that disable a Program.
    pub failures: u32,
}

impl Limits {
    /// The design maximum. A Program can never exceed these budgets.
    pub const MAX: Self = Self {
        window_max: 64,
        sql_bytes: 8192,
        output_bytes: 16384,
        delta_items: 256,
        delta_bytes: 262_144,
        steps: 20,
        backlog: 64,
        consumers: 8,
        programs: 16,
        failures: 3,
    };
    fn clamped(self) -> Self {
        let m = Self::MAX;
        Self {
            window_max: self.window_max.clamp(1, m.window_max),
            sql_bytes: self.sql_bytes.clamp(1, m.sql_bytes),
            output_bytes: self.output_bytes.clamp(1, m.output_bytes),
            delta_items: self.delta_items.clamp(1, m.delta_items),
            delta_bytes: self.delta_bytes.clamp(1, m.delta_bytes),
            steps: self.steps.clamp(1, m.steps),
            backlog: self.backlog.clamp(1, m.backlog),
            consumers: self.consumers.clamp(1, m.consumers),
            programs: self.programs.clamp(1, m.programs),
            failures: self.failures.clamp(1, m.failures),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::MAX
    }
}

/// What a consumer gets when it reads a Program's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlRead {
    /// The last successful result and the version it was computed at.
    Ready { text: String, version: SqlVersion },
    /// A result exists but is older than the registered `min_version`. The old
    /// value is never returned in its place.
    VersionInsufficient { have: u64, need: u64 },
    /// The Program was disabled after repeated failed updates.
    Disabled { reason: String },
    /// The Program has no result for this generation yet.
    Pending,
    /// Not a registered text consumer, the Feed is not on that Trigger, or the
    /// owner's right was withdrawn.
    Denied,
    /// No such registration.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlState {
    Active,
    /// The owner may not read the current source generation right now. No new
    /// commit is ingested and nothing is disclosed until the right is back.
    Suspended,
    Disabled,
}

/// Observable state of one registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatus {
    pub id: SqlId,
    pub owner: Owner,
    pub source: TriggerRef,
    pub state: SqlState,
    pub min_version: u64,
    /// Source generation the window currently follows.
    pub generation: u64,
    /// Commits of that generation applied to the window.
    pub revision: u64,
    /// Version of the last successful result.
    pub version: Option<SqlVersion>,
    pub failures: u32,
    pub last_error: Option<String>,
    pub disabled_reason: Option<String>,
    /// Why the Program is suspended.
    pub suspended_reason: Option<String>,
    /// Why the latest commit could not enter the window.
    pub last_rejection: Option<String>,
    /// Commits waiting for a scheduling point, for archive visibility or for
    /// the source read right.
    pub pending: usize,
    /// Commits dropped by the backlog bound or by a generation change.
    pub dropped: u64,
    /// Commits that could not enter the window.
    pub rejected: u64,
    /// Queries evaluated so far.
    pub runs: u64,
    pub last_run_us: Option<u64>,
    pub consumers: usize,
}

struct Pending {
    handle: crate::Handle,
    cp: Arc<CachePoint>,
}

/// One registration with its private window.
struct Live {
    id: SqlId,
    owner: Owner,
    source: TriggerRef,
    query: String,
    window: u32,
    min_version: u64,
    consumers: Vec<Consumer>,
    /// Result last signalled to each consumer; `None` until one is published.
    delivered: Vec<Option<String>>,
    db: Connection,
    /// Source generation the window currently follows.
    followed: crate::Handle,
    revision: u64,
    pending: VecDeque<Pending>,
    result: Option<(String, SqlVersion)>,
    /// The window changed since the last query attempt.
    dirty: bool,
    /// The window was rebased and still needs its empty-window baseline.
    rebaseline: bool,
    state: SqlState,
    failures: u32,
    last_error: Option<String>,
    disabled_reason: Option<String>,
    suspended_reason: Option<String>,
    last_rejection: Option<String>,
    dropped: u64,
    rejected: u64,
    runs: u64,
    last_run_us: Option<u64>,
}

impl Live {
    fn clear(&mut self) -> Result<()> {
        lift(&mut self.db)?;
        self.db
            .execute_batch("DELETE FROM items; DELETE FROM checkpoints;")?;
        Ok(())
    }
    /// Follow `source` from an empty window. Versions restart; no result of
    /// the previous generation survives.
    fn rebase(&mut self, source: crate::Handle) {
        let _ = self.clear();
        self.followed = source;
        self.revision = 0;
        self.result = None;
        self.delivered = vec![None; self.consumers.len()];
        self.failures = 0;
        self.last_error = None;
        self.dirty = false;
        self.rebaseline = true;
    }
    /// The empty-window result, published to every consumer as its baseline.
    fn baseline(&mut self, l: &Limits) -> Result<()> {
        let text = evaluate(&mut self.db, &self.query, &[], l.steps, l.output_bytes)?;
        self.result = Some((
            text.clone(),
            SqlVersion {
                generation: self.followed.generation,
                revision: 0,
            },
        ));
        self.delivered = vec![Some(text); self.consumers.len()];
        Ok(())
    }
    /// Add one commit to the window, dropping the commit that fell out of it.
    fn ingest(&mut self, cp: &CachePoint, revision: u64, l: &Limits) -> Result<()> {
        if cp.delta.len() > l.delta_items {
            return Err(Error::Limit);
        }
        lift(&mut self.db)?;
        let revision = i64::try_from(revision).map_err(|_| Error::Limit)?;
        let (source, turn, ring) = cp.origin.ok_or(Error::Invalid)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let oldest = revision - i64::from(self.window);
        if oldest > 0 {
            tx.execute("DELETE FROM items WHERE cp=?", [oldest])?;
            tx.execute("DELETE FROM checkpoints WHERE id=?", [oldest])?;
        }
        tx.execute(
            "INSERT INTO checkpoints VALUES(?,?,?,?)",
            params![
                revision,
                crate::harness::id(source),
                i64::try_from(turn).map_err(|_| Error::Limit)?,
                ring_code(ring)
            ],
        )?;
        let mut bytes = 0;
        for (i, v) in cp.delta.iter().enumerate() {
            let body = v.as_ref().to_string();
            bytes += body.len();
            if bytes > l.delta_bytes {
                return Err(Error::Limit);
            }
            tx.prepare_cached("INSERT INTO items VALUES(?,?,?)")?
                .execute(params![revision, i as i64, body])?;
        }
        tx.commit()?;
        Ok(())
    }
    fn disable(&mut self, reason: String) {
        self.state = SqlState::Disabled;
        self.disabled_reason = Some(reason);
        self.dropped += self.pending.len() as u64;
        self.pending.clear();
        self.dirty = false;
        // Nothing will query this window again.
        let _ = self.clear();
    }
    fn suspend(&mut self, reason: String) {
        self.state = SqlState::Suspended;
        self.suspended_reason = Some(reason);
    }
    fn resume(&mut self) {
        self.state = SqlState::Active;
        self.suspended_reason = None;
    }
    fn outcome(&self) -> SqlRead {
        if self.state == SqlState::Suspended {
            return SqlRead::Denied;
        }
        if let Some(reason) = &self.disabled_reason {
            return SqlRead::Disabled {
                reason: reason.clone(),
            };
        }
        match &self.result {
            None => SqlRead::Pending,
            Some((_, v)) if v.revision < self.min_version => SqlRead::VersionInsufficient {
                have: v.revision,
                need: self.min_version,
            },
            Some((text, v)) => SqlRead::Ready {
                text: text.clone(),
                version: *v,
            },
        }
    }
}

/// Durable node id of `cp` in the archive identified by `key`, once the
/// background writer has committed it.
fn node_of(cp: &CachePoint, key: &[u8; 16]) -> Option<i64> {
    cp.storage
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(k, _)| k == key)
        .map(|x| x.1)
}

/// Runtime registry of SQL Programs. One writer owns it; it borrows nothing.
pub struct SqlRegistry {
    kernel: u64,
    acl: Acl,
    limits: Limits,
    programs: Vec<Live>,
    next_id: u64,
}

impl SqlRegistry {
    /// Every non-host owner is denied until the host installs an ACL.
    pub fn new(kernel: &crate::Kernel) -> Self {
        Self::with_acl(kernel, |_, _, _| false)
    }
    pub fn with_acl(
        kernel: &crate::Kernel,
        acl: impl Fn(crate::Handle, crate::Handle, Access) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_limits(kernel, acl, Limits::default())
    }
    pub fn with_limits(
        kernel: &crate::Kernel,
        acl: impl Fn(crate::Handle, crate::Handle, Access) -> bool + Send + Sync + 'static,
        limits: Limits,
    ) -> Self {
        Self {
            kernel: kernel.id,
            acl: Arc::new(acl),
            limits: limits.clamped(),
            programs: Vec::new(),
            next_id: 1,
        }
    }
    pub fn limits(&self) -> Limits {
        self.limits
    }
    pub fn len(&self) -> usize {
        self.programs.len()
    }
    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
    }
    /// Live registrations in registration order.
    pub fn ids(&self) -> impl Iterator<Item = SqlId> + '_ {
        self.programs.iter().map(|p| p.id)
    }
    fn live(&self, id: SqlId) -> Option<&Live> {
        self.programs.iter().find(|p| p.id == id)
    }

    /// Register one query over the source's committed window.
    ///
    /// Checked before anything is recorded: window and query size, consumer
    /// count, the owner's read right on the source, the owner's signal or text
    /// right on every consumer for each way that consumer declares, and that
    /// the query is an allowed read-only SELECT. The empty-window result is
    /// stored as the baseline.
    pub fn register(
        &mut self,
        source: TriggerRef,
        query: &str,
        window: u32,
        min_version: u64,
        consumers: &[Consumer],
        owner: Owner,
    ) -> std::result::Result<SqlId, Reject> {
        let l = self.limits;
        // Every reference must belong to this kernel; a foreign one can never resolve.
        if matches!(owner, Owner::Trigger(h) if h.kernel != self.kernel)
            || source.kernel != self.kernel
            || consumers.iter().any(|c| c.trigger.kernel != self.kernel)
        {
            return Err(Reject::Invalid);
        }
        if self.programs.len() >= l.programs {
            return Err(Reject::Limit);
        }
        if window == 0 || window > l.window_max || query.len() > l.sql_bytes {
            return Err(Reject::Limit);
        }
        if consumers.len() > l.consumers {
            return Err(Reject::Limit);
        }
        if query.is_empty() || consumers.is_empty() {
            return Err(Reject::Invalid);
        }
        let mut seen = Vec::with_capacity(consumers.len());
        for c in consumers {
            let target = c.trigger.handle();
            if (!c.signal && c.feed.is_none()) || seen.contains(&target) {
                return Err(Reject::Invalid);
            }
            seen.push(target);
        }
        if !allowed(&self.acl, owner, source.handle(), Access::Read) {
            return Err(Reject::SourceUnreadable);
        }
        for c in consumers {
            let target = c.trigger.handle();
            if (c.signal && !allowed(&self.acl, owner, target, Access::Signal))
                || (c.feed.is_some() && !allowed(&self.acl, owner, target, Access::Text))
            {
                return Err(Reject::ConsumerDenied);
            }
        }
        let mut db = open_live().map_err(|e| Reject::Query(describe(&e)))?;
        let text = match evaluate(&mut db, query, &[], l.steps, l.output_bytes) {
            Ok(text) => text,
            Err(Error::Limit) => return Err(Reject::Limit),
            Err(e) => return Err(Reject::Query(describe(&e))),
        };
        let id = SqlId(self.next_id);
        self.next_id = self.next_id.checked_add(1).ok_or(Reject::Limit)?;
        self.programs.push(Live {
            id,
            owner,
            source,
            query: query.to_owned(),
            window,
            min_version,
            delivered: vec![Some(text.clone()); consumers.len()],
            consumers: consumers.to_vec(),
            db,
            followed: source.handle(),
            revision: 0,
            pending: VecDeque::new(),
            result: Some((
                text,
                SqlVersion {
                    generation: source.generation,
                    revision: 0,
                },
            )),
            dirty: false,
            rebaseline: false,
            state: SqlState::Active,
            failures: 0,
            last_error: None,
            disabled_reason: None,
            suspended_reason: None,
            last_rejection: None,
            dropped: 0,
            rejected: 0,
            runs: 0,
            last_run_us: None,
        });
        Ok(id)
    }

    /// Trusted entry: drop a registration and its window.
    pub fn revoke(&mut self, id: SqlId) -> bool {
        let before = self.programs.len();
        self.programs.retain(|p| p.id != id);
        self.programs.len() != before
    }
    /// The same on behalf of `owner`, which must own the registration.
    pub fn revoke_as(&mut self, owner: Owner, id: SqlId) -> std::result::Result<(), Reject> {
        let p = self.live(id).ok_or(Reject::Unknown)?;
        if owner != Owner::Host && p.owner != owner {
            return Err(Reject::NotOwner);
        }
        self.revoke(id).then_some(()).ok_or(Reject::Unknown)
    }
    /// Point a registration at another source Trigger. The window empties,
    /// versions restart from the empty-window baseline, and the new source
    /// must be readable by the owner. A disabled Program cannot be revived.
    pub fn rebind(
        &mut self,
        owner: Owner,
        id: SqlId,
        source: TriggerRef,
    ) -> std::result::Result<(), Reject> {
        let l = self.limits;
        let Some(p) = self.programs.iter_mut().find(|p| p.id == id) else {
            return Err(Reject::Unknown);
        };
        if owner != Owner::Host && p.owner != owner {
            return Err(Reject::NotOwner);
        }
        if p.state == SqlState::Disabled {
            return Err(Reject::Disabled);
        }
        if source.kernel != self.kernel {
            return Err(Reject::Invalid);
        }
        if !allowed(&self.acl, p.owner, source.handle(), Access::Read) {
            return Err(Reject::SourceUnreadable);
        }
        p.source = source;
        if p.state == SqlState::Suspended {
            p.resume();
        }
        if source.handle() != p.followed {
            p.rebase(source.handle());
            p.rebaseline = false;
            if let Err(e) = p.baseline(&l) {
                p.failures = 1;
                p.last_error = Some(describe(&e));
            }
        }
        Ok(())
    }

    /// Commit path. Records one successful commit for every Program that
    /// follows its source and whose owner may still read that source. Runs no
    /// query and blocks on nothing.
    pub fn observe(&mut self, cp: &Arc<CachePoint>) -> usize {
        let Some((handle, _, _)) = cp.origin else {
            return 0;
        };
        if handle.kernel != self.kernel {
            return 0;
        }
        let mut accepted = 0;
        let acl = &self.acl;
        for p in &mut self.programs {
            if p.state == SqlState::Disabled || !p.source.matches(handle) {
                continue;
            }
            // The read right is re-checked before the commit is taken in.
            if !allowed(acl, p.owner, handle, Access::Read) {
                p.suspend("source read right withdrawn".to_owned());
                continue;
            }
            if p.state == SqlState::Suspended {
                p.resume();
            }
            if p.pending.len() >= self.limits.backlog {
                p.pending.pop_front();
                p.dropped += 1;
            }
            p.pending.push_back(Pending {
                handle,
                cp: cp.clone(),
            });
            accepted += 1;
        }
        accepted
    }

    /// Scheduling point. Applies the commits the archive has confirmed
    /// visible, in order, then evaluates each due Program once. Commits of
    /// several updates are merged into that single query; the result version
    /// is the latest applied commit. Returns the Programs whose result was
    /// recomputed.
    pub fn run_due(&mut self, k: &crate::Kernel, writer: &Writer, now: u64) -> Vec<SqlId> {
        let mut ran = Vec::new();
        if k.id != self.kernel {
            return ran;
        }
        let (key, visible) = (writer.key(), writer.visible());
        let l = self.limits;
        for p in &mut self.programs {
            if p.state == SqlState::Disabled {
                continue;
            }
            let Some(source) = p.source.resolve(k) else {
                // A pinned generation never comes back; a followed slot may.
                if !p.source.follows() {
                    p.disable(format!(
                        "source generation {} is gone",
                        p.followed.generation
                    ));
                }
                continue;
            };
            // The read right is re-checked before any commit is taken in: a
            // withdrawn right stops ingestion, and so does a slot that was
            // reused by a Trigger the owner may not read.
            if !allowed(&self.acl, p.owner, source, Access::Read) {
                p.suspend(if source == p.followed {
                    "source read right withdrawn".to_owned()
                } else {
                    format!(
                        "source generation {} is not readable by its owner",
                        source.generation
                    )
                });
                continue;
            }
            if p.state == SqlState::Suspended {
                p.resume();
            }
            // Only a query error counts as a failed update.
            let mut failed = None;
            if source != p.followed || p.rebaseline {
                p.rebase(source);
            }
            if p.rebaseline {
                p.rebaseline = false;
                if let Err(e) = p.baseline(&l) {
                    failed = Some(describe(&e));
                }
            }
            // Commits of a retired generation never enter the new window.
            let before = p.pending.len();
            p.pending.retain(|x| x.handle == source);
            p.dropped += (before - p.pending.len()) as u64;
            let mut applied = 0u64;
            while let Some(front) = p.pending.front() {
                if !matches!(node_of(&front.cp, &key), Some(n) if n <= visible) {
                    break;
                }
                let Some(item) = p.pending.pop_front() else {
                    break;
                };
                let Some(revision) = p.revision.checked_add(1) else {
                    p.rejected += 1;
                    p.last_rejection = Some("revision overflow".to_owned());
                    break;
                };
                match p.ingest(&item.cp, revision, &l) {
                    Ok(()) => {
                        p.revision = revision;
                        applied += 1;
                    }
                    Err(e) => {
                        // The commit can never enter the window; it is not retried
                        // and does not count as a failed query.
                        p.rejected += 1;
                        p.last_rejection = Some(describe(&e));
                    }
                }
            }
            if applied > 0 {
                p.dirty = true;
            }
            let mut ok = false;
            if p.dirty {
                // One attempt per update. A failure leaves the window dirty
                // flag clear, so nothing retries until the next commit.
                p.dirty = false;
                p.runs += 1;
                p.last_run_us = Some(now);
                match evaluate(&mut p.db, &p.query, &[], l.steps, l.output_bytes) {
                    Ok(text) => {
                        p.result = Some((
                            text,
                            SqlVersion {
                                generation: p.followed.generation,
                                revision: p.revision,
                            },
                        ));
                        ran.push(p.id);
                        ok = true;
                    }
                    Err(e) => failed = Some(describe(&e)),
                }
            }
            match (failed, ok) {
                (Some(error), _) => {
                    p.failures += 1;
                    p.last_error = Some(error.clone());
                    if p.failures >= l.failures {
                        p.disable(format!(
                            "{} consecutive failed queries; last error: {error}",
                            p.failures
                        ));
                    }
                }
                (None, true) => {
                    p.failures = 0;
                    p.last_error = None;
                }
                _ => {}
            }
        }
        ran
    }

    /// The result for a registered text consumer. The owner must still hold
    /// the text right and the read right on the source, the Feed must be a
    /// Text Feed of that Trigger, and the result must be at or above the
    /// registered `min_version`. A result of a source generation that has
    /// ended is reported as insufficient, never served.
    pub fn read(
        &self,
        k: &crate::Kernel,
        id: SqlId,
        consumer: crate::Handle,
        feed: crate::prompt::Feed,
    ) -> SqlRead {
        if k.id != self.kernel {
            return SqlRead::Denied;
        }
        let Some(p) = self.live(id) else {
            return SqlRead::Unknown;
        };
        let registered = p
            .consumers
            .iter()
            .any(|c| c.feed == Some(feed.id) && c.trigger.resolve(k) == Some(consumer));
        if !registered
            || feed.kind != crate::prompt::Kind::Text
            || !allowed(&self.acl, p.owner, consumer, Access::Text)
            || !k
                .feeds(consumer)
                .is_some_and(|mut feeds| feeds.any(|f| f.id == feed.id && f.kind == feed.kind))
        {
            return SqlRead::Denied;
        }
        // A suspended or disabled Program reports that state, whatever the
        // source looks like by now.
        if p.state != SqlState::Active {
            return p.outcome();
        }
        // Re-checked at every disclosure: a withdrawn read right denies, and a
        // result of a generation that has ended is never served.
        let current = p.source.resolve(k);
        if !allowed(
            &self.acl,
            p.owner,
            current.unwrap_or(p.followed),
            Access::Read,
        ) {
            return SqlRead::Denied;
        }
        if current != Some(p.followed) {
            return SqlRead::VersionInsufficient {
                have: 0,
                need: p.min_version.max(1),
            };
        }
        p.outcome()
    }

    /// Adapter for the host's feed resolver: text only when the read is ready.
    pub fn sample(
        &self,
        k: &crate::Kernel,
        id: SqlId,
        consumer: crate::Handle,
        feed: crate::prompt::Feed,
    ) -> Option<crate::prompt::Sample> {
        match self.read(k, id, consumer, feed) {
            SqlRead::Ready { text, .. } => Some(crate::prompt::Sample::Text(text)),
            _ => None,
        }
    }

    /// Signal every consumer whose result differs from the last one it
    /// received. `caller` is a live Program turn; the kernel re-checks the
    /// caller's rights, the consumer's signal source, the route and admission
    /// for each delivery. A refused delivery keeps the change pending, so
    /// later changes coalesce into it. Each returned turn must be finished
    /// or failed by the host.
    #[must_use = "finish or fail every returned turn"]
    pub fn signal(
        &mut self,
        k: &mut crate::Kernel,
        caller: &crate::Turn,
        now: u64,
        allow: impl Fn(crate::Handle, crate::Handle) -> bool,
        mut admit: impl FnMut() -> bool,
    ) -> Vec<crate::Turn> {
        let mut out = Vec::new();
        if k.id != self.kernel
            || !matches!(
                caller.target(),
                crate::triggers::Target::Program(_) | crate::triggers::Target::Function(_)
            )
            || !k.permits(caller.source(), crate::Rights::RUN | crate::Rights::FIRE)
            || k.lookup(caller.source())
                .and_then(|s| s.schedule)
                .is_none_or(|p| now >= p.config.expires_us)
        {
            return out;
        }
        let acl = &self.acl;
        for p in &mut self.programs {
            if p.state != SqlState::Active
                || (p.owner != Owner::Host && p.owner != Owner::Trigger(caller.source()))
            {
                continue;
            }
            // Never announce a result of a generation that has ended, or one
            // the owner may no longer read.
            let Some(source) = p.source.resolve(k) else {
                continue;
            };
            if source != p.followed || !allowed(acl, p.owner, source, Access::Read) {
                continue;
            }
            let Some((text, version)) = &p.result else {
                continue;
            };
            if version.revision < p.min_version {
                continue;
            }
            for (i, c) in p.consumers.iter().enumerate() {
                if !c.signal || p.delivered[i].as_deref() == Some(text.as_str()) {
                    continue;
                }
                let Some(to) = c.trigger.resolve(k) else {
                    continue;
                };
                if !allowed(acl, p.owner, to, Access::Signal) {
                    continue;
                }
                if let Some(t) = k.signal(caller, to, now, &allow, &mut admit) {
                    p.delivered[i] = Some(text.clone());
                    out.push(t);
                }
            }
        }
        out
    }

    pub fn status(&self, id: SqlId) -> Option<SqlStatus> {
        self.live(id).map(|p| SqlStatus {
            id: p.id,
            owner: p.owner,
            source: p.source,
            state: p.state,
            min_version: p.min_version,
            generation: p.followed.generation,
            revision: p.revision,
            version: p.result.as_ref().map(|(_, v)| *v),
            failures: p.failures,
            last_error: p.last_error.clone(),
            disabled_reason: p.disabled_reason.clone(),
            suspended_reason: p.suspended_reason.clone(),
            last_rejection: p.last_rejection.clone(),
            pending: p.pending.len(),
            dropped: p.dropped,
            rejected: p.rejected,
            runs: p.runs,
            last_run_us: p.last_run_us,
            consumers: p.consumers.len(),
        })
    }
}

#[cfg(all(test, feature = "lock-diagnostics"))]
mod revocation_journal_lock_tests {
    use super::{
        REVOCATION_JOURNAL_LOCKS, journal_lock_for, lock_revocation_journal,
        revocation_journal_lock_stats,
    };
    use std::{sync::{Arc, Mutex, mpsc}, thread, time::Duration};

    #[test]
    fn lock_stats_capture_a_waiting_acquisition() {
        let before = revocation_journal_lock_stats();
        let lock = Arc::new(Mutex::new(()));
        let guard = lock_revocation_journal(&lock);
        let worker_lock = Arc::clone(&lock);
        let (requested, received) = mpsc::channel();
        let worker = thread::spawn(move || {
            requested.send(()).unwrap();
            let guard = lock_revocation_journal(&worker_lock);
            drop(guard);
        });
        received.recv().unwrap();
        thread::sleep(Duration::from_millis(10));
        drop(guard);
        worker.join().unwrap();

        let after = revocation_journal_lock_stats();
        assert!(after.acquisitions - before.acquisitions >= 2);
        assert!(after.contended - before.contended >= 1);
        assert!(after.waited_ns > before.waited_ns);
    }

    #[test]
    fn distinct_journal_locks_do_not_serialize_each_other() {
        let first = Arc::new(Mutex::new(()));
        let second = Arc::new(Mutex::new(()));
        let first_guard = lock_revocation_journal(&first);
        let worker_lock = Arc::clone(&second);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let guard = lock_revocation_journal(&worker_lock);
            done_tx.send(()).unwrap();
            drop(guard);
        });
        ready_rx.recv().unwrap();
        done_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("a different archive journal is not blocked by the first lock");
        drop(first_guard);
        worker.join().unwrap();
    }

    #[test]
    fn journal_lock_registry_reclaims_a_dropped_path() {
        let path = std::env::temp_dir().join(format!(
            "hyperreactor-lock-registry-{}-{}",
            std::process::id(),
            super::REVOCATION_JOURNAL_TMP.load(std::sync::atomic::Ordering::Relaxed)
        ));
        let lease = journal_lock_for(Some(&path)).expect("filesystem path gets a lease");
        let key = lease.key.clone();
        assert!(
            REVOCATION_JOURNAL_LOCKS
                .get()
                .and_then(|registry| registry.lock().ok())
                .is_some_and(|registry| registry.contains_key(&key))
        );
        let second = journal_lock_for(Some(&path)).expect("same path gets a shared lease");
        drop(lease);
        assert!(
            REVOCATION_JOURNAL_LOCKS
                .get()
                .and_then(|registry| registry.lock().ok())
                .is_some_and(|registry| registry.contains_key(&key))
        );
        drop(second);
        assert!(
            REVOCATION_JOURNAL_LOCKS
                .get()
                .and_then(|registry| registry.lock().ok())
                .is_some_and(|registry| !registry.contains_key(&key))
        );
    }
}

#[cfg(test)]
mod phase9_exact_comparator_tests {
    use super::serialization_exact;
    use serde_json::Value;
    fn parse(s: &str) -> Value { serde_json::from_str(s).unwrap() }
    #[test]
    fn nested_signed_zero_and_number_forms_are_not_equal() {
        let pos = parse(r#"{"a":[0.0,{"x":1.0}],"b":{"c":[1.0,null,true,"s"]}}"#);
        let neg = parse(r#"{"a":[-0.0,{"x":1.0}],"b":{"c":[1.0,null,true,"s"]}}"#);
        assert_eq!(pos, neg, "serde Value equality aliases signed zero; comparator must not");
        assert_ne!(pos.to_string(), neg.to_string());
        assert!(!serialization_exact(&pos, &neg));
        assert!(!serialization_exact(&neg, &pos));
        assert!(serialization_exact(&pos, &pos.clone()));
        let one = parse("1");
        let one_float = parse("1.0");
        assert_ne!(one.to_string(), one_float.to_string());
        assert!(!serialization_exact(&one, &one_float));
        assert!(!serialization_exact(&one_float, &one));
        assert!(serialization_exact(&one, &parse("1")));
        assert!(serialization_exact(&one_float, &parse("1.0")));
        let bigger = parse("18446744073709551615");
        assert!(serialization_exact(&bigger, &parse("18446744073709551615")));
        assert!(!serialization_exact(&bigger, &parse("18446744073709551614")));
    }
    #[test]
    fn arrays_objects_strings_bools_and_null_match_serialization_exactly() {
        assert!(serialization_exact(&parse("[1,2,[3]]"), &parse("[1,2,[3]]")));
        assert!(!serialization_exact(&parse("[1,2]"), &parse("[2,1]")));
        assert!(serialization_exact(&parse(r#"{"a":1,"b":[true,null]}"#), &parse(r#"{"a":1,"b":[true,null]}"#)));
        let a = parse(r#"{"a":1,"b":2}"#);
        let b = parse(r#"{"b":2,"a":1}"#);
        assert_eq!(serialization_exact(&a, &b), a.to_string() == b.to_string(),
            "objects: comparator must follow the Map's actual iteration/serialization order");
        assert!(!serialization_exact(&parse("true"), &parse("false")));
        assert!(!serialization_exact(&parse("null"), &parse("false")));
        assert!(!serialization_exact(&parse("\"1\""), &parse("1")));
        assert!(!serialization_exact(&parse("\"A\""), &parse("\"a\"")));
        assert!(serialization_exact(&parse("\"A\""), &parse("\"A\"")));
    }
}

#[cfg(test)]
mod encode_memo_tests {
    use super::{Archive, ENCODE_MEMO_CAPACITY, EncodeMemo};
    use crate::{inference::Protocol, prompt::CachePoint};
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn memo_ids(memo: &EncodeMemo) -> Vec<i64> {
        memo.entries.iter().map(|(_, id)| *id).collect()
    }

    fn memo_texts(memo: &EncodeMemo) -> Vec<String> {
        memo.entries.iter().map(|(value, _)| value.to_string()).collect()
    }

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn bounded_mru_promotes_exact_hits_and_releases_evicted_values() {
        assert_eq!(ENCODE_MEMO_CAPACITY, 2, "the committed payload memo starts at capacity two");
        let mut memo = EncodeMemo::default();
        let a = Arc::new(json!({"role": "user", "content": [{"type": "input_text", "text": "A"}]}));
        let weak_a = Arc::downgrade(&a);
        memo.remember(a.clone(), 10);
        drop(a);
        assert_eq!(memo_ids(&memo), vec![10]);

        let b = Arc::new(json!({"role": "user", "content": "B"}));
        let weak_b = Arc::downgrade(&b);
        memo.remember(b.clone(), 11);
        drop(b);
        assert_eq!(memo_ids(&memo), vec![11, 10]);

        // A hit by an independently parsed, deep-cloned Value promotes A to MRU;
        // the exact comparator ignores pointer identity, not JSON spelling.
        let lookup_a = json!({"role": "user", "content": [{"type": "input_text", "text": "A"}]});
        assert_eq!(memo.find(&lookup_a), Some(10));
        assert_eq!(memo_ids(&memo), vec![10, 11]);

        // A third distinct serialization evicts the least recently used B and
        // drops the memo's Arc to it immediately.
        let c = Arc::new(json!({"n": 0.0}));
        memo.remember(c.clone(), 12);
        drop(c);
        assert_eq!(memo_ids(&memo), vec![12, 10]);
        assert!(weak_b.upgrade().is_none(), "evicted B must not stay retained by the memo");
        assert_eq!(memo.find(&parse(r#"{"n":-0.0}"#)), None, "signed zero is not an exact hit");
        assert_eq!(memo.find(&parse(r#"{"n":0.0}"#)), Some(12));
        assert_eq!(memo_ids(&memo), vec![12, 10]);

        // Integer 1 and float 1.0 do not alias either. Adding integer 1 evicts A.
        let one = Arc::new(json!({"n": 1}));
        memo.remember(one.clone(), 13);
        drop(one);
        assert_eq!(memo_ids(&memo), vec![13, 12]);
        assert!(weak_a.upgrade().is_none(), "evicted A must not stay retained by the memo");
        assert_eq!(memo.find(&json!({"n": 1.0})), None);
        assert_eq!(memo.find(&json!({"n": 1})), Some(13));
        assert_eq!(memo_ids(&memo), vec![13, 12]);

        // Re-remembering an exact duplicate replaces the old entry instead of
        // growing the bounded set; hits keep their committed row id.
        memo.remember(Arc::new(parse(r#"{"n":0.0}"#)), 12);
        assert_eq!(memo_ids(&memo), vec![12, 13]);
        assert_eq!(memo.entries.len(), ENCODE_MEMO_CAPACITY);

        let mut last = 0;
        for id in 100..200 {
            memo.remember(Arc::new(json!({"id": id})), id);
            last = id;
            assert!(memo.entries.len() <= ENCODE_MEMO_CAPACITY, "memo stays bounded");
            assert_eq!(memo_ids(&memo)[0], id, "a new committed payload enters as MRU");
        }
        assert_eq!(memo_ids(&memo), vec![last, last - 1]);
    }

    #[test]
    fn alternating_heavy_light_hits_stay_resident_in_both_orders() {
        let heavy = Arc::new(json!({"role": "user", "content": "H".repeat(4096)}));
        let light = Arc::new(json!({"role": "user", "content": "light"}));
        let mut memo = EncodeMemo::default();
        // First H,L pair misses and fills both entries; H is then the older entry.
        assert_eq!(memo.find(heavy.as_ref()), None);
        memo.remember(Arc::clone(&heavy), 31);
        assert_eq!(memo.find(light.as_ref()), None);
        memo.remember(Arc::clone(&light), 32);
        assert_eq!(memo_ids(&memo), vec![32, 31]);
        for round in 0..8 {
            assert_eq!(memo.find(heavy.as_ref()), Some(31), "round {round}: H stays an exact hit after L");
            assert_eq!(memo_ids(&memo), vec![31, 32], "a heavy hit promotes H to MRU");
            assert_eq!(memo.find(light.as_ref()), Some(32), "round {round}: L stays an exact hit after H");
            assert_eq!(memo_ids(&memo), vec![32, 31], "a light hit promotes L to MRU");
            assert_eq!(memo.entries.len(), ENCODE_MEMO_CAPACITY);
        }
        // Values are compared as JSON text, so an independently parsed deep copy
        // hits while the same numeric value with a different spelling does not.
        assert_eq!(memo.find(&json!({"role": "user", "content": "H".repeat(4096)})), Some(31));
        assert_eq!(memo.find(&json!([1])), None);
        assert_eq!(memo.find(&json!([1.0])), None);
    }

    #[test]
    fn fresh_archive_memo_is_empty_bounded_and_discarded_on_reopen() {
        let path = std::env::temp_dir().join(format!(
            "phase9-encode-memo-unit-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        cleanup(&path);
        let point = |value: Value| {
            CachePoint::committed(vec![value], vec![], Protocol::Functions).unwrap()
        };
        let a = json!({"role": "user", "content": "A committed"});
        let b = json!({"role": "assistant", "content": "B committed"});
        let c = json!({"role": "user", "content": "C committed"});
        let mut archive = Archive::open(&path).unwrap();
        assert!(archive.encode_memo.entries.is_empty(), "open starts with a fresh memo");
        archive.save(&point(a.clone())).unwrap();
        assert_eq!(memo_texts(&archive.encode_memo), vec![a.to_string()]);
        archive.save(&point(b.clone())).unwrap();
        assert_eq!(memo_texts(&archive.encode_memo), vec![b.to_string(), a.to_string()]);
        let id_c = archive.save(&point(c.clone())).unwrap();
        assert_eq!(memo_ids(&archive.encode_memo).len(), ENCODE_MEMO_CAPACITY);
        assert_eq!(memo_texts(&archive.encode_memo), vec![c.to_string(), b.to_string()]);
        let payload_c = archive.encode_memo.entries[0].1;
        let checkpoints_c: i64 = archive.db.query_row(
            "SELECT count(*) FROM checkpoints WHERE id=?",
            [id_c],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(checkpoints_c, 1);
        let rows_before: i64 = archive
            .db
            .query_row("SELECT count(*) FROM payloads", [], |row| row.get(0))
            .unwrap();
        drop(archive);

        let mut reopened = Archive::open(&path).unwrap();
        assert!(reopened.encode_memo.entries.is_empty(), "reopen must not carry old row ids");
        reopened.save(&point(c.clone())).unwrap();
        assert_eq!(memo_texts(&reopened.encode_memo), vec![c.to_string()]);
        assert_eq!(
            reopened.encode_memo.entries[0].1, payload_c,
            "a fresh memo misses and SQL lookup returns the original committed payload row id"
        );
        let rows_after: i64 = reopened
            .db
            .query_row("SELECT count(*) FROM payloads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows_after, rows_before, "reopened memo reuse adds no payload row");
        drop(reopened);
        cleanup(&path);
    }

    #[test]
    fn edit_text_handles_ascii_unicode_and_invalid_ranges() {
        use super::{Error, Op, edit_text};
        assert_eq!(edit_text("hello", &[]).unwrap(), "hello");
        assert_eq!(
            edit_text("abcdef", &[Op::Keep(2), Op::Delete(2), Op::Edit(1, "XYZ".into())]).unwrap(),
            "abXYZf"
        );
        assert_eq!(
            edit_text("A🦀BCD", &[Op::Keep(1), Op::Delete(1), Op::Edit(2, "x".into())]).unwrap(),
            "AxD"
        );
        assert!(matches!(edit_text("abc", &[Op::Keep(0)]), Err(Error::Invalid)));
        assert!(matches!(edit_text("abc", &[Op::Keep(4)]), Err(Error::Invalid)));
        assert!(matches!(edit_text("A🦀", &[Op::Delete(3)]), Err(Error::Invalid)));
    }
}
