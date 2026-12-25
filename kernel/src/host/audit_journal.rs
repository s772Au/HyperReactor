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

use super::audit_index::{redact_event, validate_redacted_record, AuditRecord};
use crate::obs::ObsEvent;
use serde::{Deserialize, Serialize};
use std::{fs::{self, File, OpenOptions}, io::Write, path::{Path, PathBuf}, sync::{Arc, Mutex, MutexGuard, PoisonError}};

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
    pub appended: u64,
    pub dropped_capacity: u64,
    pub write_errors: u64,
    pub lines_on_disk: u64,
    pub bytes_on_disk: u64,
}

struct JournalState {
    file: File,
    size: u64,
    next_seq: u64,
    last_hash: String,
    lines: u64,
    appended: u64,
    dropped_capacity: u64,
    write_errors: u64,
    io_failed: bool,
}

#[derive(Clone)]
pub struct DurableAuditJournal {
    path: PathBuf,
    max_bytes: u64,
    fsync_each_record: bool,
    state: Arc<Mutex<JournalState>>,
}
impl std::fmt::Debug for DurableAuditJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableAuditJournal").field("path", &self.path).field("max_bytes", &self.max_bytes).field("fsync_each_record", &self.fsync_each_record).finish()
    }
}

fn line_hash(v: u8, journal_seq: u64, prev: &str, record: &AuditRecord) -> Result<String, String> {
    let bytes = serde_json::to_vec(&JournalUnsigned { v, journal_seq, prev, record }).map_err(|e| format!("audit journal canonical encode: {e}"))?;
    Ok(crate::checkpoint::hex_bytes(&crate::native::sha256(&bytes)))
}

fn validate_bytes(bytes: &[u8], max_bytes: u64, path: &Path) -> Result<AuditJournalReadback, String> {
    if bytes.len() as u64 > max_bytes { return Err(format!("audit journal {} exceeds configured max_bytes {max_bytes} ({} bytes)", path.display(), bytes.len())); }
    let mut entries = Vec::new();
    let mut expected_prev = GENESIS_HASH.to_owned();
    let mut expected_seq = 1u64;
    if !bytes.is_empty() {
        if bytes.last() != Some(&b'\n') { return Err(format!("audit journal {} tail is truncated: missing trailing newline", path.display())); }
        for (index, raw) in bytes[..bytes.len()-1].split(|b| *b == b'\n').enumerate() {
            let number = index + 1;
            if raw.is_empty() { return Err(format!("audit journal {} line {number} is empty (corrupt middle)", path.display())); }
            let line: AuditJournalLine = serde_json::from_slice(raw).map_err(|e| format!("audit journal {} line {number} corrupt JSON: {e}", path.display()))?;
            if line.v != JOURNAL_VERSION { return Err(format!("audit journal {} line {number} unsupported version {}", path.display(), line.v)); }
            if line.journal_seq != expected_seq { return Err(format!("audit journal {} line {number} journal_seq {} != expected {expected_seq} (gap/rollback/corruption)", path.display(), line.journal_seq)); }
            if line.prev != expected_prev { return Err(format!("audit journal {} line {number} prev hash mismatch (broken hash chain)", path.display())); }
            let computed = line_hash(line.v, line.journal_seq, &line.prev, &line.record)?;
            if line.hash != computed { return Err(format!("audit journal {} line {number} checksum mismatch (tampered record)", path.display())); }
            // A matching checksum proves byte integrity, not trustworthy redaction.
            // Revalidate the existing record.data/keys/types/derived flags against
            // the projection grammar too; an unknown or hand-edited-but-rehashed
            // record is refused fail-closed rather than returned on readback.
            validate_redacted_record(&line.record).map_err(|why| format!("audit journal {} line {number} nonconforming redacted record: {why}", path.display()))?;
            expected_prev = line.hash.clone();
            expected_seq += 1;
            entries.push(line);
        }
    }
    Ok(AuditJournalReadback { entries, last_hash: expected_prev, bytes: bytes.len() as u64 })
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
    /// Open/create and fully validate the journal. Existing tail/mid/chain
    /// corruption or a file above the configured cap refuses startup; this
    /// never truncates or repairs existing bytes.
    pub fn open(path: &Path, max_bytes: u64, fsync_each_record: bool) -> Result<Self, String> {
        if let Some(parent) = path.parent() && !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create audit journal directory {}: {e}", parent.display()))?;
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
        let state = JournalState { file, size: summary.bytes, next_seq: summary.entries.last().map_or(1, |l| l.journal_seq + 1), last_hash: summary.last_hash, lines: summary.entries.len() as u64, appended: 0, dropped_capacity: 0, write_errors: 0, io_failed: false };
        Ok(Self { path: path.to_path_buf(), max_bytes, fsync_each_record, state: Arc::new(Mutex::new(state)) })
    }

    fn lock(&self) -> MutexGuard<'_, JournalState> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }

    /// Called synchronously by the bus observer. Performs the redaction first,
    /// then at most one bounded append (and optional sync_data). If the cap is
    /// reached the record is dropped and counted; if I/O fails the journal
    /// becomes fail-stop (later records are not appended; readback detects any
    /// partial tail). Raw event data is never written.
    pub fn append(&self, event: &ObsEvent) {
        let record = redact_event(event);
        let mut state = self.lock();
        if state.io_failed { return; }
        let unsigned = JournalUnsigned { v: JOURNAL_VERSION, journal_seq: state.next_seq, prev: &state.last_hash, record: &record };
        let unsigned_bytes = match serde_json::to_vec(&unsigned) {
            Ok(bytes) => bytes,
            Err(_) => { state.write_errors = state.write_errors.saturating_add(1); state.io_failed = true; return; }
        };
        let hash = crate::checkpoint::hex_bytes(&crate::native::sha256(&unsigned_bytes));
        let line = AuditJournalLine { v: unsigned.v, journal_seq: unsigned.journal_seq, prev: unsigned.prev.to_owned(), record: unsigned.record.clone(), hash };
        let mut bytes = match serde_json::to_vec(&line) {
            Ok(bytes) => bytes,
            Err(_) => { state.write_errors = state.write_errors.saturating_add(1); state.io_failed = true; return; }
        };
        bytes.push(b'\n');
        if state.size.saturating_add(bytes.len() as u64) > self.max_bytes {
            state.dropped_capacity = state.dropped_capacity.saturating_add(1);
            return;
        }
        let written = state.file.write_all(&bytes).and_then(|()| if self.fsync_each_record { state.file.sync_data() } else { Ok(()) });
        match written {
            Ok(()) => {
                state.size += bytes.len() as u64;
                state.lines += 1;
                state.next_seq += 1;
                state.last_hash = line.hash;
                state.appended += 1;
            }
            Err(_) => {
                state.write_errors = state.write_errors.saturating_add(1);
                state.io_failed = true;
            }
        }
    }

    pub fn path(&self) -> &Path { &self.path }
    pub fn max_bytes(&self) -> u64 { self.max_bytes }
    pub fn fsync_each_record(&self) -> bool { self.fsync_each_record }
    pub fn stats(&self) -> AuditJournalStats {
        let state = self.lock();
        AuditJournalStats { appended: state.appended, dropped_capacity: state.dropped_capacity, write_errors: state.write_errors, lines_on_disk: state.lines, bytes_on_disk: state.size }
    }
}

impl super::Host {
    /// Optional durable audit journal counters; None when audit.journal.path is disabled.
    pub fn audit_journal_stats(&self) -> Option<AuditJournalStats> { self.audit_journal.as_ref().map(DurableAuditJournal::stats) }
    /// Optional durable audit journal path; None when disabled.
    pub fn audit_journal_path(&self) -> Option<&Path> { self.audit_journal.as_ref().map(DurableAuditJournal::path) }
}
