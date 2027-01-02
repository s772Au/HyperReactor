//! Optional bounded durable append-only audit journal.
//!
//! Configured only by an explicit local `audit.journal.path`. Every entry is a
//! whitelisted, pre-redacted AuditRecord (same projection as AuditIndex), never
//! raw ObsEvent data. A SHA-256 hash chain binds each canonical line to the
//! previous hash and journal sequence. Files are append-only with a hard byte
//! cap; they are never rewritten or rotated. On open/readback every line is
//! verified fail-closed (missing newline/truncated tail, malformed line, wrong
//! sequence/prev/hash, unknown fields/non-projection data or oversized file are
//! errors). A matching hash never overrides the AuditIndex schema/redaction
//! revalidation; failed readback/open never rewrites bytes. fsync_each_record=true
//! calls sync_data after each complete record; this is not an exactly-once or
//! hardware power-loss guarantee.
//!
//! The bus observer is non-blocking: it redacts the event and `try_send`s the
//! `AuditRecord` into a bounded queue (1024 slots) drained by a dedicated
//! writer thread. It never waits for the writer or performs disk I/O. A full
//! queue drops the already-redacted record and counts one `dropped_capacity`;
//! the writer counts a record dropped because the next line would exceed
//! `max_bytes` in the same cumulative counter. Writer serialization/I/O
//! failures and a producer observing a disconnected queue both accumulate in
//! `write_errors`; a writer failure is sticky fail-stop. `stats()` first
//! flushes every record accepted before the call, and repeated snapshots never
//! re-count. A crash may leave a truncated tail line and records accepted into
//! the queue but not yet on disk; readback stays fail-closed.

use super::audit_index::{redact_event, validate_redacted_record, AuditRecord};
use crate::obs::ObsEvent;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
};

const JOURNAL_VERSION: u8 = 1;
/// Hard upper bound for journal readback, equal to the maximum configurable
/// `audit.journal.max_bytes`. A caller with a lower configured cap must use
/// `read_audit_journal_bounded` (Host::open already enforces its own cap).
pub const HARD_MAX_BYTES: u64 = 64 * 1024 * 1024;
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// One validated journal line. Field order is the canonical serde_json order
/// used for hashing (v, journal_seq, prev, record, then hash outside payload).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditJournalLine {
    pub v: u8,
    pub journal_seq: u64,
    pub prev: String,
    pub record: AuditRecord,
    pub hash: String,
}

#[derive(Serialize)]
struct JournalUnsigned<'a> { v: u8, journal_seq: u64, prev: &'a str, record: &'a AuditRecord }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditJournalReadback { pub entries: Vec<AuditJournalLine>, pub last_hash: String, pub bytes: u64 }

/// Live counters for the optional durable journal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AuditJournalStats {
    /// Records written to disk since this journal handle opened.
    pub appended: u64,
    /// Capacity drops: producer queue-full rejections + writer byte-cap drops.
    pub dropped_capacity: u64,
    /// Write errors: producer disconnected sends + writer serialize/I/O failures.
    pub write_errors: u64,
    pub lines_on_disk: u64,
    pub bytes_on_disk: u64,
}

struct JournalState {
    file: File,
    /// Held for the journal handle's lifetime; the sidecar lock file carries no
    /// audit data. Dropping the writer releases the OS lock.
    _lock: File,
    size: u64,
    next_seq: u64,
    last_hash: String,
    lines: u64,
    appended: u64,
    io_failed: bool,
}

/// Count one capacity drop on the shared cumulative counter. Producer queue-full
/// rejections and writer byte-cap drops both increment this counter under the
/// stats mutex, so concurrent drops accumulate and never overwrite each other.
fn count_dropped(stats: &Mutex<AuditJournalStats>) {
    let mut current = stats.lock().unwrap_or_else(PoisonError::into_inner);
    current.dropped_capacity = current.dropped_capacity.saturating_add(1);
}

/// Count one write error on the shared cumulative counter. Producer
/// `Disconnected` sends and writer serialize/I/O failures both increment this
/// counter under the stats mutex; neither source overwrites the other.
fn count_write_error(stats: &Mutex<AuditJournalStats>) {
    let mut current = stats.lock().unwrap_or_else(PoisonError::into_inner);
    current.write_errors = current.write_errors.saturating_add(1);
}

const JOURNAL_QUEUE_CAPACITY: usize = 1024;

enum JournalMessage {
    Record(AuditRecord),
    Flush(mpsc::Sender<()>),
    Shutdown,
}

struct JournalInner {
    sender: SyncSender<JournalMessage>,
    stats: Arc<Mutex<AuditJournalStats>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for JournalInner {
    fn drop(&mut self) {
        let _ = self.sender.send(JournalMessage::Shutdown);
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = worker.join();
        }
    }
}

fn journal_worker(
    mut state: JournalState,
    receiver: Receiver<JournalMessage>,
    max_bytes: u64,
    fsync_each_record: bool,
    stats: Arc<Mutex<AuditJournalStats>>,
) {
    while let Ok(message) = receiver.recv() {
        match message {
            JournalMessage::Record(record) => {
                DurableAuditJournal::append_one(
                    &mut state,
                    &record,
                    max_bytes,
                    fsync_each_record,
                    &stats,
                );
            }
            JournalMessage::Flush(done) => {
                let _ = done.send(());
            }
            JournalMessage::Shutdown => break,
        }
    }
}

#[derive(Clone)]
pub struct DurableAuditJournal {
    path: PathBuf,
    max_bytes: u64,
    fsync_each_record: bool,
    inner: Arc<JournalInner>,
}
impl std::fmt::Debug for DurableAuditJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableAuditJournal").field("path", &self.path).field("max_bytes", &self.max_bytes).field("fsync_each_record", &self.fsync_each_record).finish()
    }
}

// Replace closing '}' with ',"hash":"<64-hex>"}\n' = +75 net bytes.
const HASH_SUFFIX_NET_BYTES: u64 = 75;

fn line_hash_with(buf: &mut Vec<u8>, v: u8, journal_seq: u64, prev: &str, record: &AuditRecord) -> Result<String, String> {
    buf.clear();
    serde_json::to_writer(&mut *buf, &JournalUnsigned { v, journal_seq, prev, record }).map_err(|e| format!("audit journal canonical encode: {e}"))?;
    Ok(crate::checkpoint::hex_bytes(&crate::native::sha256(buf)))
}

fn validate_bytes(bytes: &[u8], max_bytes: u64, path: &Path) -> Result<AuditJournalReadback, String> {
    if bytes.len() as u64 > max_bytes { return Err(format!("audit journal {} exceeds configured max_bytes {max_bytes} ({} bytes)", path.display(), bytes.len())); }
    let mut entries: Vec<AuditJournalLine> = Vec::new();
    let mut hash_buf = Vec::new();
    let mut expected_seq = 1u64;
    if !bytes.is_empty() {
        if bytes.last() != Some(&b'\n') { return Err(format!("audit journal {} tail is truncated: missing trailing newline", path.display())); }
        for (index, raw) in bytes[..bytes.len()-1].split(|b| *b == b'\n').enumerate() {
            let number = index + 1;
            if raw.is_empty() { return Err(format!("audit journal {} line {number} is empty (corrupt middle)", path.display())); }
            let line: AuditJournalLine = serde_json::from_slice(raw).map_err(|e| format!("audit journal {} line {number} corrupt JSON: {e}", path.display()))?;
            if line.v != JOURNAL_VERSION { return Err(format!("audit journal {} line {number} unsupported version {}", path.display(), line.v)); }
            if line.journal_seq != expected_seq { return Err(format!("audit journal {} line {number} journal_seq {} != expected {expected_seq} (gap/rollback/corruption)", path.display(), line.journal_seq)); }
            let expected_prev = entries.last().map_or(GENESIS_HASH, |l| l.hash.as_str());
            if line.prev != expected_prev { return Err(format!("audit journal {} line {number} prev hash mismatch (broken hash chain)", path.display())); }
            let computed = line_hash_with(&mut hash_buf, line.v, line.journal_seq, &line.prev, &line.record)?;
            if line.hash != computed { return Err(format!("audit journal {} line {number} checksum mismatch (tampered record)", path.display())); }
            // A matching checksum proves byte integrity, not trustworthy redaction.
            // Revalidate the existing record.data/keys/types/derived flags against
            // the projection grammar too; an unknown or hand-edited-but-rehashed
            // record is refused fail-closed rather than returned on readback.
            validate_redacted_record(&line.record).map_err(|why| format!("audit journal {} line {number} nonconforming redacted record: {why}", path.display()))?;
            expected_seq += 1;
            entries.push(line);
        }
    }
    let last_hash = entries.last().map_or_else(|| GENESIS_HASH.to_owned(), |l| l.hash.clone());
    Ok(AuditJournalReadback { entries, last_hash, bytes: bytes.len() as u64 })
}

/// Read back and fully validate a journal without creating or modifying files.
/// Missing/truncated/mid-corrupt/rolled-back/nonconforming/oversized files are
/// errors. This standalone helper does not know a Host's lower configured cap;
/// it enforces only the documented hard bound `HARD_MAX_BYTES` (64MiB, equal to
/// the maximum configurable journal max_bytes). Callers with a configured lower
/// cap, including Host::open, must use `read_audit_journal_bounded` / its own cap.
pub fn read_audit_journal(path: &Path) -> Result<AuditJournalReadback, String> {
    read_audit_journal_bounded(path, HARD_MAX_BYTES)
}

/// Read back with the caller's configured journal byte cap. Refuses before
/// reading if metadata already exceeds `max_bytes` or the hard 64MiB bound;
/// rechecks actual bytes after read. This never creates/truncates/rewrites a
/// file. Valid journals up to the configured cap keep the exact same v1 format
/// and hash-chain contract; tightening only rejects previously invalid data.
pub fn read_audit_journal_bounded(path: &Path, max_bytes: u64) -> Result<AuditJournalReadback, String> {
    let cap = max_bytes.min(HARD_MAX_BYTES);
    let meta = fs::metadata(path).map_err(|e| format!("cannot read audit journal {}: {e}", path.display()))?;
    if meta.len() > cap { return Err(format!("audit journal {} exceeds configured max_bytes {cap} ({} bytes)", path.display(), meta.len())); }
    let bytes = fs::read(path).map_err(|e| format!("cannot read audit journal {}: {e}", path.display()))?;
    validate_bytes(&bytes, cap, path)
}

impl DurableAuditJournal {
    /// Open/create and fully validate the journal. A sidecar `<path>.lock` is
    /// held exclusively for this handle's lifetime, so a second live writer
    /// refuses startup instead of interleaving a second hash chain. Existing
    /// tail/mid/chain corruption or a file above the configured cap refuses
    /// startup; this never truncates or repairs existing bytes.
    pub fn open(path: &Path, max_bytes: u64, fsync_each_record: bool) -> Result<Self, String> {
        if let Some(parent) = path.parent() && !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create audit journal directory {}: {e}", parent.display()))?;
        }
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                format!(
                    "cannot open audit journal lock {}: {e}",
                    lock_path.display()
                )
            })?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!(
                    "audit journal {} is already owned by another writer",
                    path.display()
                ));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock audit journal {}: {e}", path.display()));
            }
        }
        let existing = match fs::metadata(path) {
            Ok(meta) => {
                if meta.len() > max_bytes { return Err(format!("audit journal {} exceeds configured max_bytes {max_bytes} ({} bytes)", path.display(), meta.len())); }
                fs::read(path).map_err(|e| format!("cannot read audit journal {}: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot stat audit journal {}: {e}", path.display())),
        };
        let summary = validate_bytes(&existing, max_bytes, path)?;
        let file = OpenOptions::new().read(true).append(true).create(true).open(path).map_err(|e| format!("cannot open audit journal {}: {e}", path.display()))?;
        let state = JournalState {
            file,
            _lock: lock,
            size: summary.bytes,
            next_seq: summary.entries.last().map_or(1, |l| l.journal_seq + 1),
            last_hash: summary.last_hash,
            lines: summary.entries.len() as u64,
            appended: 0,
            io_failed: false,
        };
        let stats = Arc::new(Mutex::new(AuditJournalStats {
            lines_on_disk: summary.entries.len() as u64,
            bytes_on_disk: summary.bytes,
            ..AuditJournalStats::default()
        }));
        let (sender, receiver) = mpsc::sync_channel(JOURNAL_QUEUE_CAPACITY);
        let worker_stats = Arc::clone(&stats);
        let worker = thread::Builder::new()
            .name("audit-journal-writer".to_owned())
            .spawn(move || {
                journal_worker(state, receiver, max_bytes, fsync_each_record, worker_stats)
            })
            .map_err(|e| format!("cannot start audit journal writer: {e}"))?;
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes,
            fsync_each_record,
            inner: Arc::new(JournalInner {
                sender,
                stats,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    /// Redact and queue one record for the dedicated writer. The bus observer
    /// never retains a raw `ObsEvent` in the bounded queue, takes a file lock,
    /// or performs disk I/O. If the queue is full, the redacted record is
    /// dropped and counted in `dropped_capacity` rather than delaying the
    /// real-time path; a disconnected queue counts in `write_errors`.
    pub fn append(&self, event: &ObsEvent) {
        let record = redact_event(event);
        match self.inner.sender.try_send(JournalMessage::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => count_dropped(&self.inner.stats),
            Err(TrySendError::Disconnected(_)) => count_write_error(&self.inner.stats),
        }
    }

    /// Wait until every record accepted before this call has reached the
    /// writer. `stats` calls this fence before returning counters, and `Drop`
    /// sends shutdown and joins the worker after all accepted records drain.
    pub fn flush(&self) {
        let (done, ready) = mpsc::channel();
        if self.inner.sender.send(JournalMessage::Flush(done)).is_ok() {
            let _ = ready.recv();
        }
    }

    fn stats_snapshot(&self) -> AuditJournalStats {
        self.flush();
        *self
            .inner
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn append_one(
        state: &mut JournalState,
        record: &AuditRecord,
        max_bytes: u64,
        fsync_each_record: bool,
        stats: &Arc<Mutex<AuditJournalStats>>,
    ) {
        if state.io_failed {
            // Sticky fail-stop: the failure was already counted once; later
            // accepted records are not written and are not capacity drops.
            return;
        }
        let unsigned = JournalUnsigned {
            v: JOURNAL_VERSION,
            journal_seq: state.next_seq,
            prev: &state.last_hash,
            record,
        };
        let mut bytes = match serde_json::to_vec(&unsigned) {
            Ok(bytes) if bytes.last() == Some(&b'}') => bytes,
            Ok(_) | Err(_) => {
                state.io_failed = true;
                count_write_error(stats);
                return;
            }
        };
        if state
            .size
            .saturating_add((bytes.len() as u64).saturating_add(HASH_SUFFIX_NET_BYTES))
            > max_bytes
        {
            count_dropped(stats);
            return;
        }
        let hash = crate::checkpoint::hex_bytes(&crate::native::sha256(&bytes));
        // Splice `"hash"` in place before closing '}' rather than cloning `AuditRecord`
        // and re-serializing the whole line. `bytes` preserves exact `AuditJournalLine` field order.
        bytes.pop();
        bytes.reserve(76);
        bytes.extend_from_slice(br#","hash":""#);
        bytes.extend_from_slice(hash.as_bytes());
        bytes.extend_from_slice(b"\"}\n");
        let written = state.file.write_all(&bytes).and_then(|()| {
            if fsync_each_record {
                state.file.sync_data()
            } else {
                Ok(())
            }
        });
        match written {
            Ok(()) => {
                state.size += bytes.len() as u64;
                state.lines += 1;
                state.next_seq += 1;
                state.last_hash = hash;
                state.appended += 1;
                // Only writer-owned gauges are assigned here. Cumulative drop
                // and error counters are incremented in place by producer and
                // writer; mirroring them from `state` (or a max merge) would
                // lose counts from the other side.
                let mut current = stats.lock().unwrap_or_else(PoisonError::into_inner);
                current.appended = state.appended;
                current.lines_on_disk = state.lines;
                current.bytes_on_disk = state.size;
            }
            Err(_) => {
                state.io_failed = true;
                count_write_error(stats);
            }
        }
    }

    pub fn path(&self) -> &Path { &self.path }
    pub fn max_bytes(&self) -> u64 { self.max_bytes }
    pub fn fsync_each_record(&self) -> bool { self.fsync_each_record }
    pub fn stats(&self) -> AuditJournalStats {
        self.stats_snapshot()
    }
}

impl super::Host {
    /// Optional durable audit journal counters; None when audit.journal.path is disabled.
    pub fn audit_journal_stats(&self) -> Option<AuditJournalStats> { self.audit_journal.as_ref().map(DurableAuditJournal::stats) }
    /// Optional durable audit journal path; None when disabled.
    pub fn audit_journal_path(&self) -> Option<&Path> { self.audit_journal.as_ref().map(DurableAuditJournal::path) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::{EventKind, ObsEvent};
    use serde_json::json;

    #[test]
    fn append_matches_canonical_struct_encoding_and_readback() {
        let dir = std::env::temp_dir().join(format!("hr_audit_journal_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("journal.jsonl");
        let journal = DurableAuditJournal::open(&path, HARD_MAX_BYTES, false).unwrap();
        let ev1 = ObsEvent { seq: 1, at_us: 100, kind: EventKind::RoundStarted, trigger: None, round: Some(1), data: json!({"ok": true, "mode": "fast"}) };
        let ev2 = ObsEvent { seq: 2, at_us: 200, kind: EventKind::RoundFinished, trigger: None, round: Some(1), data: json!({"count": 2}) };
        journal.append(&ev1);
        journal.append(&ev2);
        let _ = journal.stats();

        let raw = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        let readback = read_audit_journal(&path).unwrap();
        assert_eq!(readback.entries.len(), 2);
        for (raw_line, parsed) in lines.iter().zip(readback.entries.iter()) {
            assert_eq!(raw_line.as_bytes(), serde_json::to_vec(parsed).unwrap().as_slice());
        }

        // Exact-capacity drop happens before hashing/writing and leaves prior chain intact.
        // A second writer needs the single-writer lock from the first handle.
        drop(journal);
        let exact_cap = readback.bytes;
        let capped = DurableAuditJournal::open(&path, exact_cap, false).unwrap();
        capped.append(&ev2);
        assert_eq!(capped.stats().dropped_capacity, 1);
        assert_eq!(fs::read(&path).unwrap().len() as u64, exact_cap);
        assert_eq!(read_audit_journal(&path).unwrap().entries.len(), 2);
        drop(capped);
        let _ = fs::remove_dir_all(&dir);
    }

    fn unit_event(seq: u64, at_us: u64, data: serde_json::Value) -> ObsEvent {
        ObsEvent {
            seq,
            at_us,
            kind: EventKind::RoundStarted,
            trigger: None,
            round: Some(1),
            data,
        }
    }

    fn unsigned_line_len(seq: u64, prev: &str, record: &AuditRecord) -> u64 {
        serde_json::to_vec(&JournalUnsigned {
            v: JOURNAL_VERSION,
            journal_seq: seq,
            prev,
            record,
        })
        .unwrap()
        .len() as u64
            + HASH_SUFFIX_NET_BYTES
    }

    #[test]
    fn queue_full_and_byte_cap_drops_accumulate_without_max_overwrite() {
        let dir =
            std::env::temp_dir().join(format!("hr_audit_journal_counting_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("journal.jsonl");
        let ev1 = unit_event(1, 100, json!({"ok": true}));
        let ev2 = unit_event(2, 200, json!({"count": 2}));
        let opened = DurableAuditJournal::open(&path, HARD_MAX_BYTES, false).unwrap();
        opened.append(&ev1);
        opened.append(&ev2);
        assert_eq!(opened.stats().appended, 2);
        drop(opened);
        let baseline = read_audit_journal(&path).unwrap();
        assert_eq!(baseline.entries.len(), 2);
        let exact_cap = baseline.bytes;

        let big = unit_event(3, 300, json!({"id": "x".repeat(90)}));
        let small = unit_event(3, 301, json!({"ok": true}));
        let big_len = unsigned_line_len(3, &baseline.last_hash, &redact_event(&big));
        let small_len = unsigned_line_len(3, &baseline.last_hash, &redact_event(&small));
        assert!(
            small_len + 1 < big_len,
            "fixture must make only the big record exceed the remaining room"
        );
        // Remaining room fits exactly the small record, never the big one.
        let max_bytes = exact_cap + big_len - 1;
        assert!(exact_cap + small_len <= max_bytes);
        assert!(exact_cap + big_len > max_bytes);

        let capped = DurableAuditJournal::open(&path, max_bytes, false).unwrap();
        // Deterministically fill a real 1024-slot producer queue with no
        // consumer, then trigger the actual `TrySendError::Full` branch twice.
        // This producer handle shares `capped`'s counters, as Host observers do.
        let (sender, receiver) = mpsc::sync_channel(JOURNAL_QUEUE_CAPACITY);
        let blocked = DurableAuditJournal {
            path: PathBuf::from("queue-full-producer-test"),
            max_bytes,
            fsync_each_record: false,
            inner: Arc::new(JournalInner {
                sender,
                stats: Arc::clone(&capped.inner.stats),
                worker: Mutex::new(None),
            }),
        };
        for _ in 0..JOURNAL_QUEUE_CAPACITY {
            blocked.append(&small);
        }
        assert_eq!(
            capped.inner.stats.lock().unwrap().dropped_capacity,
            0,
            "queue exactly full still accepted the 1024th record"
        );
        blocked.append(&small);
        blocked.append(&small);
        assert_eq!(
            capped.inner.stats.lock().unwrap().dropped_capacity,
            2,
            "two real TrySendError::Full rejections are two producer drops"
        );
        // Disconnect this producer-only handle first so its shutdown send
        // cannot block on the still-full queue.
        drop(receiver);
        drop(blocked);

        // The byte-cap drop runs through the real writer thread and flush fence.
        capped.append(&big);
        let after_cap = capped.stats();
        assert_eq!(
            after_cap.dropped_capacity, 3,
            "queue-full 2 + byte-cap 1 must sum: {after_cap:?}"
        );
        assert_eq!(after_cap.appended, 0);
        assert_eq!(after_cap.write_errors, 0);
        assert_eq!(
            fs::read(&path).unwrap().len() as u64,
            exact_cap,
            "byte-cap drop writes nothing"
        );

        // Repeated snapshots after the flush fence never re-count the same drop.
        assert_eq!(capped.stats().dropped_capacity, 3);
        assert_eq!(capped.stats().dropped_capacity, 3);

        // A later successful write must not overwrite either drop source.
        capped.append(&small);
        let after_success = capped.stats();
        assert_eq!(
            after_success.dropped_capacity, 3,
            "success must preserve queue-full + byte-cap total: {after_success:?}"
        );
        assert_eq!(after_success.write_errors, 0);
        assert_eq!(after_success.appended, 1);
        assert_eq!(after_success.lines_on_disk, 3);
        assert_eq!(after_success.bytes_on_disk, exact_cap + small_len);
        drop(capped);

        let readback =
            read_audit_journal(&path).expect("mixed byte-cap drop and append keeps a valid chain");
        assert_eq!(readback.entries.len(), 3);
        assert_eq!(readback.bytes, exact_cap + small_len);
        assert_eq!(readback.entries[2].journal_seq, 3);
        assert_eq!(readback.entries[2].record, redact_event(&small));
        let _ = fs::remove_dir_all(&dir);
    }

    fn disconnected_journal(stats: Arc<Mutex<AuditJournalStats>>) -> DurableAuditJournal {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        DurableAuditJournal {
            path: PathBuf::from("disconnected-test"),
            max_bytes: HARD_MAX_BYTES,
            fsync_each_record: false,
            inner: Arc::new(JournalInner {
                sender,
                stats,
                worker: Mutex::new(None),
            }),
        }
    }

    #[test]
    fn producer_disconnect_and_writer_failure_write_errors_accumulate_without_overwrite() {
        let dir =
            std::env::temp_dir().join(format!("hr_audit_journal_errors_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("readonly.jsonl");
        fs::write(&path, b"").unwrap();
        let stats = Arc::new(Mutex::new(AuditJournalStats::default()));
        let producer = disconnected_journal(Arc::clone(&stats));
        let ev = unit_event(7, 700, json!({"ok": true}));
        producer.append(&ev);
        producer.append(&ev);
        assert_eq!(
            stats.lock().unwrap().write_errors,
            2,
            "two Disconnected sends are two write errors"
        );
        // Real writer failure: the writer's handle is read-only, so write_all
        // fails deterministically after serialization and the byte-cap check.
        let record = redact_event(&ev);
        let lock_file = OpenOptions::new().read(true).open(&path).unwrap();
        let mut state = JournalState {
            file: OpenOptions::new().read(true).open(&path).unwrap(),
            _lock: lock_file,
            size: 0,
            next_seq: 1,
            last_hash: GENESIS_HASH.to_owned(),
            lines: 0,
            appended: 0,
            io_failed: false,
        };
        DurableAuditJournal::append_one(&mut state, &record, HARD_MAX_BYTES, false, &stats);
        assert!(state.io_failed, "write failure is sticky fail-stop");
        let after = *stats.lock().unwrap();
        assert_eq!(
            after.write_errors, 3,
            "producer disconnected 2 + writer failure 1 must sum: {after:?}"
        );
        assert_eq!(
            after.dropped_capacity, 0,
            "write failures are not capacity drops"
        );
        assert_eq!(after.appended, 0);
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            0,
            "failed write leaves no bytes"
        );
        // Sticky fail-stop neither re-counts the same failure nor advances stats.
        DurableAuditJournal::append_one(&mut state, &record, HARD_MAX_BYTES, false, &stats);
        assert_eq!(stats.lock().unwrap().write_errors, 3);
        drop(state);
        let _ = fs::remove_dir_all(&dir);
    }
}
