//! Durable dynamic-state checkpoints and recovery format (P08 / G-06, schema v1).
//!
//! This module is deliberately independent from the in-memory execution bodies:
//! it stores definitions, permissions, counters and redacted macro metadata only.
//! Model/provider keys, raw conversation history, pending tool arguments and
//! live tickets/threads are never included. In-flight *descriptors* are retained
//! so a restart can report them once as interrupted/abandoned/uncertain; they are
//! never restarted or replayed.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use crate::Rights;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HandleCheckpoint {
    pub kernel: u64,
    pub slot: usize,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct KernelCheckpoint {
    pub kernel_id: u64,
    pub capacity: usize,
    pub sequence: u64,
    pub clock: u64,
    pub slots: Vec<SlotCheckpoint>,
}

/// Redacted summary of a pending broadcast event present at export time. The
/// event payload itself never enters a checkpoint; restore drops the offer once
/// and reports it as restarted (never replays it).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PendingEventCheckpoint {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub opportunity_us: u64,
    pub first_refused_us: u64,
    pub attempts: u32,
    pub superseded: u32,
    pub deadline_us: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCheckpoint {
    pub base: u64,
    pub tick: u64,
    pub matched: Option<bool>,
    pub cooldown_until: u64,
    pub last: u64,
    pub owed: u32,
    pub spent: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed_due: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_due: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailing_due: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub opportunities: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ticks_skipped: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ticks_coalesced: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ticks_admission_refused: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_event: Option<PendingEventCheckpoint>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub event_offered: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub event_admitted: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub event_merged: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub event_dropped: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RecipeCheckpoint {
    /// Empty when the prefix is an archive node loaded through `ArchiveHost::prefix`.
    pub anchor_node: Option<i64>,
    pub routes: Vec<(String, HandleCheckpoint)>,
    pub advanced_tg: bool,
    pub macro_only: bool,
    pub tg_grammar: String,
    pub tg_base: String,
    pub search_enabled: bool,
    pub core_tools: bool,
    pub core_allowed: Option<Vec<String>>,
    pub menu_actions: Vec<String>,
    /// Fresh root prefix only (never a committed chat log): items and the core
    /// catalog needed to reconstruct it when there is no archive node.
    pub fresh_items: Option<Vec<Value>>,
    pub fresh_core: Option<Vec<Value>>,
    pub protocol: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotCheckpoint {
    pub slot: usize,
    pub generation: u64,
    pub ring: String,
    pub rights: u32,
    pub config: Value,
    pub version: u64,
    pub fires: u64,
    pub last_fire_us: Option<u64>,
    pub created_at_us: u64,
    pub updated_at_us: u64,
    pub paused: bool,
    /// An unstarted confirmation is still due after an explicit resume.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_grace: bool,
    pub stopped: bool,
    pub run_revoked: bool,
    pub terminal: Option<String>,
    pub terminal_at: u64,
    pub runtime: RuntimeCheckpoint,
    pub recipe: Option<RecipeCheckpoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ConfigStoreCheckpoint {
    pub id: String,
    pub config: Value,
    pub version: u64,
    pub at_us: u64,
    pub by: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ConfigStateCheckpoint {
    pub id: String,
    pub state: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessCheckpoint {
    pub configs: Vec<ConfigStoreCheckpoint>,
    pub states: Vec<ConfigStateCheckpoint>,
    pub clearance: BTreeMap<String, u8>,
    /// P05 semantic content-class grants per trigger id. `None` marks a
    /// pre-P05 credential snapshot (safe migration: both sides become
    /// zero/NONE, never silently promoted); new snapshots always carry Some.
    #[serde(default)]
    pub classes: Option<BTreeMap<String, crate::content_class::ContentClass>>,
    pub extra: Vec<(HandleCheckpoint, HandleCheckpoint, String, Option<HandleCheckpoint>)>,
    pub clock: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PermGrantCheckpoint {
    pub id: u64,
    pub holder: String,
    pub target: String,
    pub right: Value,
    pub level: String,
    pub issuer: String,
    pub upstream: Option<u64>,
    pub issued_at_us: u64,
    pub revoked: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PermCeilingCheckpoint {
    pub holder: String,
    pub target: String,
    pub right: Value,
    pub level: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PermCheckpoint {
    pub grants: Vec<PermGrantCheckpoint>,
    pub ceilings: Vec<PermCeilingCheckpoint>,
    pub next_id: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacroPublishedCheckpoint {
    pub def: Value,
    pub publisher: String,
    pub published_at_us: u64,
    pub approval_revoked: bool,
    pub retired_at_us: Option<u64>,
    pub invocations: u64,
    pub expired_at_save: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacroRegistryCheckpoint {
    pub entries: Vec<MacroPublishedCheckpoint>,
    pub approvers: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacroGrantCheckpoint {
    pub id: u64,
    pub holder: String,
    pub macro_id: String,
    pub version: u32,
    pub level: String,
    pub issuer: String,
    pub upstream: Option<u64>,
    pub issued_at_us: u64,
    pub revoked: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacroGrantsCheckpoint {
    pub grants: Vec<MacroGrantCheckpoint>,
    pub next_id: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacrosCheckpoint {
    pub registry: MacroRegistryCheckpoint,
    pub grants: MacroGrantsCheckpoint,
    /// Next invocation id: never reuse an old invocation/ticket namespace.
    pub next_invocation: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MacroBindingCheckpoint {
    pub code: char,
    pub id: String,
    pub version: u32,
    pub label: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HostCheckpoint {
    pub now: u64,
    #[serde(default)]
    pub macro_bindings: Vec<HostMacroBindingCheckpoint>,
    #[serde(default)]
    pub caller_scopes: Vec<HostCallerScopeCheckpoint>,
    /// Archive ACL ledger sources created by this Host (W6.6 / P08). Kept here
    /// so a restart can revoke rows whose authority the checkpoint says is gone
    /// instead of orphaning or re-granting them. Absent in older v1 attempt files.
    #[serde(default)]
    pub archive_acl: Vec<ArchiveAclCheckpoint>,
    #[serde(default)]
    pub archive_owned: Vec<HandleCheckpoint>,
    #[serde(default)]
    pub archive_grants: Vec<HostArchiveGrantCheckpoint>,
    /// ArchiveHost's host-only identity tables (principal overrides plus each
    /// handle's clearance/content classes). `None` marks a pre-P05 snapshot;
    /// new snapshots always carry Some and are validated against Harness.
    #[serde(default)]
    pub archive_identities: Option<Vec<ArchiveIdentityCheckpoint>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HostMacroBindingCheckpoint { pub handle: HandleCheckpoint, pub bindings: Vec<MacroBindingCheckpoint> }
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HostCallerScopeCheckpoint { pub handle: HandleCheckpoint, pub scope: Value }
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HostArchiveGrantCheckpoint { pub handle: HandleCheckpoint, pub branch: i64 }
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchivePrincipalCheckpoint {
    pub id: String,
    /// "system" | "supervisor" | "reactor".
    pub ring: String,
    pub clearance: u8,
    pub allowed_classes: crate::content_class::ContentClass,
    pub host: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveIdentityCheckpoint {
    pub handle: HandleCheckpoint,
    #[serde(default)]
    pub principal: Option<ArchivePrincipalCheckpoint>,
    #[serde(default)]
    pub clearance: u8,
    #[serde(default)]
    pub content_classes: crate::content_class::ContentClass,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveGrantFingerprintCheckpoint {
    #[serde(default)]
    pub fields: Option<crate::field_acl::FieldAccess>,
    pub issuer: String,
    pub at: i64,
    #[serde(default)]
    pub derived_from: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveAclCheckpoint {
    /// own_branch | read | pending_revoke
    pub kind: String,
    pub holder: String,
    pub target: Option<HandleCheckpoint>,
    /// read | edit
    pub verb: String,
    pub grant_id: i64,
    pub source_read: Option<u64>,
    /// Archive branch root this SQL grant row authorizes. Older v1 snapshots
    /// omit it; restore derives it from the row id before any lineage check.
    #[serde(default)]
    pub branch: Option<i64>,
    /// Exact identity of the SQL row this entry attributed. `None` on old
    /// snapshots or durable revocation intents; old rows are never trusted for
    /// carry/keep because SQLite may reuse an integer grant id for a successor.
    #[serde(default)]
    pub fingerprint: Option<ArchiveGrantFingerprintCheckpoint>,
}

/// One descriptor of work that existed when the checkpoint was taken. The
/// execution body itself is never serialized: no request, stream, token, thread,
/// ticket or device handle crosses the restart boundary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PendingItem {
    pub kind: String,
    pub id: String,
    pub round: Option<u64>,
    pub trigger: Option<HandleCheckpoint>,
    /// Root round of the pending work chain, when it belongs to one.
    #[serde(default)]
    pub round_root: Option<u64>,
    /// Macro identity/version for macro invocations and macro model steps.
    #[serde(default)]
    pub macro_id: Option<String>,
    #[serde(default)]
    pub macro_version: Option<u32>,
    /// Host dispatch epoch/generation for this pending descriptor.
    #[serde(default)]
    pub epoch: Option<u64>,
}

/// Unique within one checkpoint lineage, including when process-local
/// stream counters, round numbers and adapter tickets restart at one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceActionId {
    pub session: u64,
    pub stream: (u64, u64),
    pub call: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceOutcome {
    /// May have reached the adapter before it returned a ticket.
    Possible,
    /// Adapter returned a ticket. No terminal result has been committed.
    Pending,
    Applied,
    Rejected,
    Uncertain,
}

/// Audit evidence only. No action arguments, error text or executable handles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRecord {
    pub id: DeviceActionId,
    pub trigger: HandleCheckpoint,
    pub round: Option<u64>,
    pub effect_id: u64,
    pub invocation: Option<u64>,
    pub ticket: Option<u64>,
    pub outcome: DeviceOutcome,
    pub at_us: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PendingCheckpoint {
    /// Redacted audit history plus outstanding actions. Omit empty extensions
    /// so existing v1 checksums remain valid without migration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device_records: Vec<DeviceRecord>,
    pub model_rounds: Vec<PendingItem>,
    pub macro_invocations: Vec<PendingItem>,
    pub program_invocations: Vec<PendingItem>,
    pub device_effects: Vec<PendingItem>,
    /// Granular per-dispatch write-ahead descriptors persisted immediately
    /// before external model/macro/modelstep/program/device dispatch. They
    /// replace the coarse step barrier for work that actually left the host;
    /// old checkpoints without this field decode it as empty.
    #[serde(default)]
    pub dispatches: Vec<PendingItem>,
    /// Write-ahead barrier for a Host::step that is in progress. A durable Host
    /// fsyncs this marker before the step may dispatch any model/device work; if
    /// the process dies inside the step, recovery reports this one uncertain item
    /// rather than silently omitting the step's effects.
    #[serde(default)]
    pub step_write_ahead: Option<PendingItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRef {
    pub path: Option<String>,
    pub present: bool,
    pub visible_version: i64,
    pub head_count: u64,
    /// Stronger per-Trigger head evidence for schema-v1 r2 files: each saved
    /// contract slot with a committed head must still have that head (or a
    /// newer descendant id, since node ids are monotonic) after restart.
    #[serde(default)]
    pub heads: Vec<ArchiveHeadCheckpoint>,
    /// PHASE49 durable evidence for the additive item-level label tables and
    /// the node-label audit high-water mark. The archive DB remains the sole
    /// durable authority (rows are not duplicated into the JSON snapshot); this
    /// digest plus persistent revision lets recovery detect an older/corrupt
    /// archive that lost explicit item-label metadata while accepting newer
    /// legitimate metadata. Older checkpoints omit this field and stay readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_labels: Option<ItemLabelEvidence>,
}
/// Digest/counts of the archive's item-level privacy metadata at checkpoint
/// time. Only metadata is captured (never item bodies, actor names or raw audit
/// rows). `revision` is the archive's single persistent monotonic
/// `item_label_revision` value, bumped once per metadata-changing transaction;
/// same-revision state must match the digest exactly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ItemLabelEvidence {
    pub revision: u64,
    pub item_audit_max: u64,
    pub node_audit_max: u64,
    pub labeled_nodes: u64,
    pub item_rows: u64,
    pub digest: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ArchiveHeadCheckpoint { pub handle: HandleCheckpoint, pub node: i64 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointPayload {
    pub schema_version: u32,
    pub revision: u64,
    pub saved_at_us: u64,
    pub archive: ArchiveRef,
    pub kernel: KernelCheckpoint,
    pub harness: HarnessCheckpoint,
    pub permissions: PermCheckpoint,
    pub macros: MacrosCheckpoint,
    pub host: HostCheckpoint,
    pub pending: PendingCheckpoint,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointEnvelope {
    pub payload: CheckpointPayload,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    Io(String),
    Corrupt(String),
    ChecksumMismatch,
    UnsupportedSchema(u32),
    Locked(String),
    ArchiveMismatch(String),
}
impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(s) => write!(f, "checkpoint I/O error: {s}"),
            Self::Corrupt(s) => write!(f, "checkpoint corrupt: {s}"),
            Self::ChecksumMismatch => f.write_str("checkpoint checksum mismatch"),
            Self::UnsupportedSchema(v) => write!(f, "unsupported checkpoint schema version {v}"),
            Self::Locked(s) => write!(f, "checkpoint path already owned: {s}"),
            Self::ArchiveMismatch(s) => write!(f, "checkpoint archive mismatch: {s}"),
        }
    }
}
impl std::error::Error for CheckpointError {}

pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes { out.push_str(&format!("{b:02x}")); }
    out
}

/// Canonical JSON bytes for the checksum: compact serde_json with sorted object
/// keys (serde_json's default Map is a BTreeMap) and fixed struct field order.
pub fn canonical_payload(payload: &CheckpointPayload) -> Result<Vec<u8>, CheckpointError> {
    serde_json::to_vec(payload).map_err(|e| CheckpointError::Corrupt(e.to_string()))
}
pub fn payload_checksum(payload: &CheckpointPayload) -> Result<String, CheckpointError> {
    Ok(hex_bytes(&crate::native::sha256(&canonical_payload(payload)?)))
}

impl CheckpointPayload {
    pub fn seal(mut self) -> Result<CheckpointEnvelope, CheckpointError> {
        self.schema_version = SCHEMA_VERSION;
        let checksum = payload_checksum(&self)?;
        Ok(CheckpointEnvelope { payload: self, checksum })
    }
}

/// Parse and verify one serialized envelope. Schema v0 (a pre-release flat
/// document without host/pending fields) is migrated to v1 after its checksum
/// has been verified. Unknown/future versions and extra fields fail closed.
pub fn decode_envelope(bytes: &[u8]) -> Result<CheckpointEnvelope, CheckpointError> {
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(CheckpointError::Corrupt("checkpoint exceeds size bound".to_owned()));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| CheckpointError::Corrupt(format!("not valid JSON: {e}")))?;
    let obj = value.as_object().ok_or_else(|| CheckpointError::Corrupt("envelope is not an object".to_owned()))?;
    let payload_value = obj.get("payload").ok_or_else(|| CheckpointError::Corrupt("missing payload".to_owned()))?;
    let version = payload_value.get("schema_version").and_then(Value::as_u64).unwrap_or(0) as u32;
    let checksum = obj.get("checksum").and_then(Value::as_str).ok_or_else(|| CheckpointError::Corrupt("missing checksum".to_owned()))?.to_owned();
    match version {
        0 => {
            // v0: no host/pending sections; checksum is over the v0 JSON value.
            let expected = hex_bytes(&crate::native::sha256(&serde_json::to_vec(payload_value).map_err(|e| CheckpointError::Corrupt(e.to_string()))?));
            if expected != checksum { return Err(CheckpointError::ChecksumMismatch); }
            let mut migrated = payload_value.clone();
            let m = migrated.as_object_mut().ok_or_else(|| CheckpointError::Corrupt("payload is not an object".to_owned()))?;
            m.insert("schema_version".to_owned(), Value::from(SCHEMA_VERSION));
            m.entry("host".to_owned()).or_insert_with(|| serde_json::to_value(HostCheckpoint::default()).unwrap());
            m.entry("pending".to_owned()).or_insert_with(|| serde_json::to_value(PendingCheckpoint::default()).unwrap());
            // v0 predates P05 credentials and host archive identities. Remove a
            // modern harness.classes field if a fixture carried it, so migration
            // is the explicit legacy fail-closed pair (cleared on restore).
            if let Some(harness) = m.get_mut("harness").and_then(Value::as_object_mut) { harness.remove("classes"); }
            let payload: CheckpointPayload = serde_json::from_value(migrated)
                .map_err(|e| CheckpointError::Corrupt(format!("invalid migrated payload: {e}")))?;
            payload.seal()
        }
        1 => {
            let envelope: CheckpointEnvelope = serde_json::from_value(value)
                .map_err(|e| CheckpointError::Corrupt(format!("invalid envelope: {e}")))?;
            let expected = payload_checksum(&envelope.payload)?;
            if expected != envelope.checksum { return Err(CheckpointError::ChecksumMismatch); }
            Ok(envelope)
        }
        other => Err(CheckpointError::UnsupportedSchema(other)),
    }
}

/// Durable checkpoint file owner. Holds an exclusive owner marker for the whole
/// lifetime of one Host; a stale marker whose process is gone is reclaimed.
pub struct CheckpointStore {
    path: PathBuf,
    lock_path: PathBuf,
    lock: File,
    revision: u64,
}
impl std::fmt::Debug for CheckpointStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointStore").field("path", &self.path).field("revision", &self.revision).finish()
    }
}
impl CheckpointStore {
    fn lock_path_for(path: &Path) -> PathBuf {
        let mut name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "checkpoint".to_owned());
        name.push_str(".lock");
        path.with_file_name(name)
    }
    fn acquire_lock(path: &Path) -> Result<(PathBuf, File), CheckpointError> {
        let lock_path = Self::lock_path_for(path);
        for attempt in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    let _ = file.sync_all();
                    return Ok((lock_path, file));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                    let stale = fs::read_to_string(&lock_path).ok().and_then(|s| s.trim().parse::<u32>().ok()).and_then(process_alive) == Some(false);
                    if stale { let _ = fs::remove_file(&lock_path); continue; }
                    return Err(CheckpointError::Locked(lock_path.display().to_string()));
                }
                Err(e) => return Err(CheckpointError::Io(format!("{}: {e}", lock_path.display()))),
            }
        }
        Err(CheckpointError::Locked(lock_path.display().to_string()))
    }
    /// Open (creating parent directories) and exclusively own `path`. Does not
    /// create or modify the checkpoint file itself.
    pub fn open(path: &Path) -> Result<Self, CheckpointError> {
        if let Some(parent) = path.parent() && !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| CheckpointError::Io(format!("{}: {e}", parent.display())))?;
        }
        let (lock_path, lock) = Self::acquire_lock(path)?;
        Ok(Self { path: path.to_path_buf(), lock_path, lock, revision: 0 })
    }
    pub fn path(&self) -> &Path { &self.path }
    pub fn revision(&self) -> u64 { self.revision }
    pub fn set_revision(&mut self, revision: u64) { self.revision = revision; }
    /// Read and verify the primary checkpoint, if present.
    pub fn load(&self) -> Result<Option<CheckpointEnvelope>, CheckpointError> {
        let meta = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CheckpointError::Io(format!("{}: {e}", self.path.display()))),
        };
        if meta.len() > MAX_CHECKPOINT_BYTES { return Err(CheckpointError::Corrupt("checkpoint exceeds size bound".to_owned())); }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        File::open(&self.path).map_err(|e| CheckpointError::Io(format!("{}: {e}", self.path.display())))?.read_to_end(&mut bytes).map_err(|e| CheckpointError::Io(e.to_string()))?;
        decode_envelope(&bytes).map(Some)
    }
    /// Atomically replace the primary with a sealed payload of `revision`.
    /// The previous primary is kept as `.prev`; the primary is only replaced by
    /// a fully written and fsynced temporary file. On any error `self.path` is
    /// still the previous good record and the caller must fail-stop.
    pub fn save(&mut self, payload: CheckpointPayload) -> Result<u64, CheckpointError> {
        let revision = payload.revision;
        if revision == 0 || revision <= self.revision && self.path.exists() {
            return Err(CheckpointError::Corrupt(format!("non-increasing checkpoint revision {revision} after {}", self.revision)));
        }
        let envelope = payload.seal()?;
        let bytes = serde_json::to_vec(&envelope).map_err(|e| CheckpointError::Corrupt(e.to_string()))?;
        if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
            return Err(CheckpointError::Corrupt("checkpoint exceeds size bound".to_owned()));
        }
        let tmp = self.path.with_extension("checkpoint.tmp");
        let mut file = File::create(&tmp).map_err(|e| CheckpointError::Io(format!("{}: {e}", tmp.display())))?;
        file.write_all(&bytes).map_err(|e| CheckpointError::Io(format!("write {}: {e}", tmp.display())))?;
        file.sync_all().map_err(|e| CheckpointError::Io(format!("fsync {}: {e}", tmp.display())))?;
        drop(file);
        if self.path.exists() {
            let prev = self.path.with_extension("checkpoint.prev");
            let _ = fs::copy(&self.path, &prev);
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(CheckpointError::Io(format!("atomic replace {}: {e}", self.path.display())));
        }
        if let Some(parent) = self.path.parent() { let _ = File::open(parent).and_then(|d| d.sync_all()); }
        self.revision = revision;
        Ok(revision)
    }
}
impl Drop for CheckpointStore {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
        let _ = self.lock.sync_all();
    }
}

fn ring_checkpoint(r: crate::Ring) -> String {
    match r { crate::Ring::System => "system".to_owned(), crate::Ring::Supervisor => "supervisor".to_owned(), crate::Ring::Reactor => "reactor".to_owned() }
}
fn parse_ring(s: &str) -> Option<crate::Ring> {
    match s { "system" => Some(crate::Ring::System), "supervisor" => Some(crate::Ring::Supervisor), "reactor" => Some(crate::Ring::Reactor), _ => None }
}
pub(crate) fn actor_checkpoint(a: &crate::contract::Actor) -> String {
    match a { crate::contract::Actor::Host => "host".to_owned(), crate::contract::Actor::System => "system".to_owned(), crate::contract::Actor::Trigger(id) => format!("T:{id}") }
}
pub(crate) fn parse_actor(s: &str) -> Result<crate::contract::Actor, String> {
    if s == "host" { Ok(crate::contract::Actor::Host) } else if s == "system" { Ok(crate::contract::Actor::System) } else if let Some(id) = s.strip_prefix("T:") { Ok(crate::contract::Actor::Trigger(id.to_owned())) } else { Err(format!("unknown checkpoint actor {s}")) }
}

/// Read the contract-configured Triggers (definitions, identity, lifecycle counters
/// and recipe descriptors) out of a live Kernel. Legacy slots and ephemeral
/// locks/tokens/threads never cross the boundary.
pub fn export_kernel(kernel: &crate::Kernel) -> Result<KernelCheckpoint, CheckpointError> {
    let mut slots = Vec::new();
    for (index, slot) in kernel.slots.iter().enumerate() {
        let Some(config) = &slot.config else { continue };
        let runtime = &slot.runtime;
        slots.push(SlotCheckpoint {
            slot: index, generation: slot.generation, ring: ring_checkpoint(slot.ring), rights: slot.rights.bits(),
            config: config.to_value(), version: slot.version.get(), fires: slot.fires, last_fire_us: slot.last_fire_us,
            created_at_us: slot.created_at_us, updated_at_us: slot.updated_at_us,
            paused: slot.paused,
            pending_grace: slot.state == crate::State::PendingGrace,
            // Already started confirmations are interrupted, never replayed.
            // A silent confirmation can also leave a non-terminal vacant slot.
            stopped: slot.stopped || matches!(slot.state, crate::State::InGrace | crate::State::Draining)
                || (slot.state == crate::State::Vacant && slot.terminal.is_none()),
            run_revoked: slot.run_revoked,
            terminal: slot.terminal.as_ref().map(|t| serde_json::to_value(t).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "running".to_owned())),
            terminal_at: slot.terminal_at,
            runtime: RuntimeCheckpoint { base: runtime.base, tick: runtime.tick, matched: runtime.matched, cooldown_until: runtime.cooldown_until, last: runtime.last, owed: runtime.owed, spent: runtime.spent, owed_due: runtime.owed_due.iter().copied().collect(), pending_due: runtime.pending_due, trailing_due: runtime.trailing_due, opportunities: runtime.opportunities, ticks_skipped: runtime.ticks_skipped, ticks_coalesced: runtime.ticks_coalesced, ticks_admission_refused: runtime.ticks_admission_refused, pending_event: runtime.pending_offer.as_ref().map(|pending| { let (source, name) = match &pending.event { crate::triggers::Event::ConditionNamed { name, .. } => ("condition", Some(name.clone())), crate::triggers::Event::Condition(_) => ("condition", None), crate::triggers::Event::Signal { name } => ("signal", Some(name.clone())), crate::triggers::Event::ExternalChannel { channel } => ("external", Some(channel.clone())), crate::triggers::Event::External => ("external", None), _ => ("event", None) }; PendingEventCheckpoint { source: source.to_owned(), name, opportunity_us: pending.opportunity_us, first_refused_us: pending.first_refused_us, attempts: pending.attempts, superseded: pending.superseded, deadline_us: pending.deadline_us, last_reason: pending.last_reason.to_owned() } }), event_offered: runtime.event_offered, event_admitted: runtime.event_admitted, event_merged: runtime.event_merged, event_dropped: runtime.event_dropped },
            recipe: slot.recipe.as_ref().map(|recipe| recipe.checkpoint_export()),
        });
    }
    Ok(KernelCheckpoint { kernel_id: kernel.id, capacity: kernel.slots.len(), sequence: kernel.sequence, clock: kernel.clock, slots })
}

/// Restore definitions/identities/counters into a fresh Kernel. No old round,
/// pending replacement, queue, recipe anchor or token is restored; all restored
/// running contract instances come back paused until the host explicitly resumes
/// them. Terminal (revoked/expired/exhausted) instances stay terminal.
pub fn restore_kernel(kernel: &mut crate::Kernel, cp: &KernelCheckpoint) -> Result<Vec<HandleCheckpoint>, CheckpointError> {
    if cp.capacity != kernel.slots.len() {
        return Err(CheckpointError::Corrupt(format!("checkpoint kernel slot capacity {} does not match configured {}", cp.capacity, kernel.slots.len())));
    }
    let mut fresh = vec![crate::Slot::default(); cp.capacity];
    for sc in &cp.slots {
        if sc.slot >= fresh.len() || fresh[sc.slot].generation != 0 { return Err(CheckpointError::Corrupt("invalid or duplicate checkpoint slot".to_owned())); }
        if sc.generation == 0 { return Err(CheckpointError::Corrupt("restored slot has zero generation".to_owned())); }
        let ring = parse_ring(&sc.ring).ok_or_else(|| CheckpointError::Corrupt("unknown ring in checkpoint".to_owned()))?;
        let config: crate::contract::TriggerConfig = serde_json::from_value(sc.config.clone()).map_err(|e| CheckpointError::Corrupt(format!("invalid recovered TriggerConfig: {e}")))?;
        if let Err(violations) = crate::contract::validate::validate(&config) { return Err(CheckpointError::Corrupt(format!("recovered TriggerConfig violates contract: {violations:?}"))); }
        let version = crate::contract::ConfigVersion::new(sc.version).ok_or_else(|| CheckpointError::Corrupt("restored config version 0".to_owned()))?;
        let terminal = match &sc.terminal { Some(s) => Some(serde_json::from_value::<crate::contract::Status>(Value::String(s.clone())).map_err(|e| CheckpointError::Corrupt(format!("unknown terminal status: {e}")))?), None => None };
        let config = Arc::new(config);
        let slot = &mut fresh[sc.slot];
        slot.generation = sc.generation; slot.ring = ring; slot.rights = Rights::from_bits(sc.rights);
        slot.config = Some(config.clone()); slot.version = version; slot.fires = sc.fires; slot.last_fire_us = sc.last_fire_us;
        slot.created_at_us = sc.created_at_us; slot.updated_at_us = sc.updated_at_us; slot.run_revoked = sc.run_revoked;
        slot.stopped = sc.stopped;
        slot.paused = terminal.is_none(); // recovery.on_restart=pause: every live restored instance waits for explicit resume
        slot.terminal = terminal; slot.terminal_at = sc.terminal_at;
        slot.state = if sc.pending_grace {
            if sc.stopped || terminal.is_some() {
                return Err(CheckpointError::Corrupt("a stopped trigger cannot owe Grace".to_owned()));
            }
            crate::State::PendingGrace
        } else if terminal.is_some() {
            crate::State::Vacant
        } else {
            crate::State::Running
        };
        slot.cancellation = (config.target.kind != crate::contract::config::TargetKind::Llm).then(Default::default);
        let mut owed_due: std::collections::VecDeque<u64> = sc.runtime.owed_due.iter().copied().collect();
        if owed_due.is_empty() && sc.runtime.owed > 0 {
            owed_due.extend(std::iter::repeat(sc.runtime.base).take(sc.runtime.owed as usize));
        }
        slot.runtime = crate::triggers::ConfigRuntime { base: sc.runtime.base, tick: sc.runtime.tick, matched: sc.runtime.matched, cooldown_until: sc.runtime.cooldown_until, last: sc.runtime.last, owed: sc.runtime.owed, owed_due, spent: sc.runtime.spent, opportunities: sc.runtime.opportunities, ticks_skipped: sc.runtime.ticks_skipped, ticks_coalesced: sc.runtime.ticks_coalesced, ticks_admission_refused: sc.runtime.ticks_admission_refused, pending_due: sc.runtime.pending_due, trailing_due: sc.runtime.trailing_due, pending_offer: None, event_offered: sc.runtime.event_offered, event_admitted: sc.runtime.event_admitted, event_merged: sc.runtime.event_merged, event_dropped: sc.runtime.event_dropped.saturating_add(u64::from(sc.runtime.pending_event.is_some())) };
        slot.last_error = None; // free-form model/provider errors never enter a checkpoint
    }
    kernel.id = cp.kernel_id;
    kernel.sequence = cp.sequence;
    kernel.clock = cp.clock;
    kernel.slots = fresh;
    kernel.events.clear();
    kernel.event_notices.clear();
    kernel.inflight.clear();
    let mut handles = Vec::new();
    for sc in &cp.slots {
        kernel.rebind(sc.slot);
        handles.push(HandleCheckpoint { kernel: cp.kernel_id, slot: sc.slot, generation: sc.generation });
        if let Some(pending) = &sc.runtime.pending_event {
            let source = match pending.source.as_str() {
                "signal" => "signal",
                "external" => "external",
                _ => "condition",
            };
            kernel.event_notices.push_back(crate::triggers::EventNotice {
                trigger: crate::Handle { kernel: cp.kernel_id, slot: sc.slot, generation: sc.generation },
                at_us: cp.clock,
                opportunity_us: pending.opportunity_us,
                outcome: "dropped",
                source,
                name: pending.name.clone(),
                reason: Some("restarted"),
                waited_us: cp.clock.saturating_sub(pending.first_refused_us),
                attempts: pending.attempts,
                merged: pending.superseded,
                merged_into: None,
            });
        }
    }
    Ok(handles)
}

/// Early explicit resume of a restored Trigger. Only an instance that was
/// paused by recovery (or was already paused) can resume; stopped, revoked,
/// expired, exhausted and draining terminal states cannot be resurrected.
pub fn resume_restored_trigger(kernel: &mut crate::Kernel, h: crate::Handle) -> bool {
    if h.kernel != kernel.id { return false; }
    let Some(slot) = kernel.slots.get_mut(h.slot).filter(|s| s.generation == h.generation) else { return false; };
    if slot.config.is_none() || !matches!(slot.state, crate::State::Running | crate::State::PendingGrace) || slot.stopped || slot.terminal.is_some() || slot.pending.is_some() { return false; }
    slot.paused = false;
    let Some(config) = slot.config.clone() else { return false; };
    if !config.lifecycle.enabled {
        let mut next = (*config).clone();
        next.lifecycle.enabled = true;
        slot.config = Some(Arc::new(next));
        // A resumed instance is a resource-usage change, not a new definition:
        // keep the restored configuration version and runtime counters.
    }
    true
}

/// Whether a process id still names a live process. `None` means the platform
/// could not answer, in which case a leftover is kept instead of guessed at.
#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> Option<bool> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: plain Win32 query calls; the handle is closed on every path that
    // opened one and the out-pointer is a valid local.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return Some(GetLastError() != ERROR_INVALID_PARAMETER);
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some(code == STILL_ACTIVE as u32)
    }
}

#[cfg(not(windows))]
pub(crate) fn process_alive(pid: u32) -> Option<bool> {
    let proc = std::path::Path::new("/proc");
    if !proc.is_dir() {
        return None;
    }
    Some(proc.join(pid.to_string()).exists())
}
