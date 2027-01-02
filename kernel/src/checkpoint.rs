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
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_CHECKPOINT_BYTES: u64 = 32 * 1024 * 1024;
/// Hard format ceilings for restored catch-up debt. A valid snapshot cannot
/// need more entries than these; the per-slot cap prevents a tiny corrupt
/// snapshot (owed = u32::MAX with an empty legacy owed_due list) from
/// expanding to a multi-gigabyte allocation during restore, and the total cap
/// bounds many-slot files.
const MAX_RESTORED_OWED_DUE: u64 = crate::triggers::MAX_CATCH_UP_DEBT as u64;
pub(crate) const MAX_RESTORED_OWED_DUE_TOTAL: u64 = 1_000_000;
// Catch-up scheduling budgets a slot with the same constant the restore format
// enforces here, so the runtime per-slot ceiling and the format ceiling cannot
// drift apart.
const _: () = assert!(MAX_RESTORED_OWED_DUE == crate::triggers::MAX_CATCH_UP_DEBT as u64);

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
    /// Original archive binding retained across commits and handoffs.
    pub anchor_node: Option<i64>,
    /// Exact durable prefix when it differs from the original binding.
    /// Omitting it preserves the serialized bytes of earlier checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_node: Option<i64>,
    /// Commits since the current rewind cycle began. Missing at a cycle
    /// boundary and in older snapshots, which start from the saved prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_depth: Option<u64>,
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

/// Only negative policy survives. Entry indices are local to a program table.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryDenialCheckpoint {
    pub program: u64,
    pub function: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotCheckpoint {
    pub slot: usize,
    pub generation: u64,
    pub ring: String,
    pub rights: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_entries: Vec<EntryDenialCheckpoint>,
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
    /// Preserve a consumed generation without reserving its slot. Older
    /// snapshots cannot distinguish a natural end from a fire-only stop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub naturally_ended: bool,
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
    /// Host-installed any/track bindings only. Older snapshots carry no
    /// binding evidence. Never infer it from a slot number after restart.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub builtin_tools: BTreeMap<String, HandleCheckpoint>,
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
    /// Optional versioned recovery fences for the one dynamic AnyMatching
    /// ledger. Absent in older v1 snapshots (which restore with no Any fence).
    /// Only numeric task/identity hashes, states, reasons, times and counts are
    /// stored: never task text, candidate labels/bounds, frames or pixels.
    /// Unknown, malformed or over-limit snapshots fail closed on decode and
    /// restore; they are never truncated or silently dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any_fences: Option<AnyFenceCheckpoint>,
}

mod any_fence;
pub use any_fence::{
    ANY_FENCE_CHECKPOINT_VERSION, ANY_FENCE_MAX_BYTES, ANY_FENCE_MAX_CONSUMED_PER_TASK,
    ANY_FENCE_MAX_PENDING, ANY_FENCE_MAX_QUARANTINE_PER_TASK, ANY_FENCE_MAX_TASKS,
    AnyFenceCheckpoint, AnyFenceIdentity, AnyFencePendingCheckpoint, AnyFenceQuarantineCheckpoint,
    AnyFenceReasonCheckpoint, AnyFenceSummary, AnyFenceTaskCheckpoint, AnyFenceTaskKey,
};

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
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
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
    // Missing schema_version is legacy v0. A present value that is not a
    // non-negative integer, or does not fit u32, must fail closed instead of
    // truncating (e.g. 2^32) into the v0 migration branch.
    let version = match payload_value.get("schema_version") {
        Some(value) => {
            let raw = value
                .as_u64()
                .ok_or_else(|| CheckpointError::Corrupt("schema_version is not a non-negative integer".to_owned()))?;
            u32::try_from(raw).map_err(|_| {
                CheckpointError::Corrupt(format!("schema_version {raw} does not fit in u32"))
            })?
        }
        None => 0,
    };
    let checksum = obj.get("checksum").and_then(Value::as_str).ok_or_else(|| CheckpointError::Corrupt("missing checksum".to_owned()))?;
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
            if let Some(fences) = &envelope.payload.host.any_fences {
                fences.validate().map_err(|e| CheckpointError::Corrupt(format!("invalid AnyMatching fence snapshot: {e}")))?;
            }
            Ok(envelope)
        }
        other => Err(CheckpointError::UnsupportedSchema(other)),
    }
}

/// Read at most `max + 1` bytes from `reader` into a buffer whose initial
/// allocation is capped at `max`. A metadata length is only a hint because the
/// file can grow after it is checked; callers reject a returned length above
/// `max` instead of letting `read_to_end` allocate without a bound.
pub(crate) fn read_bounded<R: Read>(
    reader: R,
    max: u64,
    initial_capacity: usize,
) -> std::io::Result<Vec<u8>> {
    let max = max.min(usize::MAX as u64);
    let mut bytes = Vec::with_capacity(initial_capacity.min(max as usize));
    let mut limited = reader.take(max.saturating_add(1));
    limited.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_checkpoint_stream<R: Read>(
    reader: R,
    max: u64,
    initial_capacity: usize,
) -> Result<Vec<u8>, CheckpointError> {
    let bytes = read_bounded(reader, max, initial_capacity)
        .map_err(|e| CheckpointError::Io(e.to_string()))?;
    if bytes.len() as u64 > max {
        return Err(CheckpointError::Corrupt(
            "checkpoint exceeds size bound".to_owned(),
        ));
    }
    Ok(bytes)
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
    fn lock_path_is_owned(lock_path: &Path, locked: &File) -> bool {
        let Some(identity) = file_identity(locked) else {
            return false;
        };
        let Ok(along_path) = File::open(lock_path) else {
            return false;
        };
        file_identity(&along_path) == Some(identity)
    }

    fn marker_reclaimable(file: &mut File) -> bool {
        const MAX_MARKER_BYTES: u64 = 256;
        if file.seek(SeekFrom::Start(0)).is_err() {
            return false;
        }
        let mut bytes = Vec::new();
        {
            let mut limited = (&mut *file).take(MAX_MARKER_BYTES + 1);
            if limited.read_to_end(&mut bytes).is_err() {
                return false;
            }
        }
        if bytes.len() as u64 > MAX_MARKER_BYTES {
            return false;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return false;
        };
        let text = text.trim();
        if text.is_empty() {
            return true;
        }
        let Ok(pid) = text.parse::<u32>() else {
            return false;
        };
        pid == std::process::id() || process_alive(pid) == Some(false)
    }
    fn acquire_lock(path: &Path) -> Result<(PathBuf, File), CheckpointError> {
        let lock_path = Self::lock_path_for(path);
        // The OS lock is the exclusive ownership proof across new processes;
        // the kernel releases it when its owner dies. Opening and locking are
        // separate steps, so an owner's Drop can unlink the path after this
        // handle opened the old inode. Verify the path still names the locked
        // inode, and retry a bounded number of times when it does not.
        for _ in 0..8 {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|e| CheckpointError::Io(format!("{}: {e}", lock_path.display())))?;
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(CheckpointError::Locked(lock_path.display().to_string()));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(CheckpointError::Io(format!("{}: {e}", lock_path.display())));
                }
            }
            if !Self::lock_path_is_owned(&lock_path, &file) {
                // This handle names an unlinked/replaced inode; releasing it
                // without touching the path lets the next attempt claim the
                // marker that actually exists now.
                drop(file);
                continue;
            }
            // The marker may still belong to a live process using the older
            // create_new/PID protocol (which does not take the OS lock). Do not
            // rewrite or truncate it: release our brief OS lock and refuse.
            // Only an empty, dead-PID or self-PID marker may be reclaimed.
            if !Self::marker_reclaimable(&mut file) {
                drop(file);
                return Err(CheckpointError::Locked(lock_path.display().to_string()));
            }
            if !Self::lock_path_is_owned(&lock_path, &file) {
                drop(file);
                continue;
            }
            if let Err(e) = file.seek(SeekFrom::Start(0)) {
                return Err(CheckpointError::Io(format!("{}: {e}", lock_path.display())));
            }
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.sync_all();
            return Ok((lock_path, file));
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
        let file = File::open(&self.path)
            .map_err(|e| CheckpointError::Io(format!("{}: {e}", self.path.display())))?;
        let bytes = read_checkpoint_stream(&file, MAX_CHECKPOINT_BYTES, meta.len() as usize)?;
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
        // Unlink before releasing the OS lock so a replacement owner that
        // creates a fresh marker cannot have this owner delete it.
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

fn entry_denials(
    kernel: &crate::Kernel,
    slot: &crate::Slot,
) -> Result<Vec<EntryDenialCheckpoint>, CheckpointError> {
    let mut denied = slot.unbound_denials.clone();
    for &(target, ref grant) in &slot.grants {
        if !matches!(grant, crate::entries::CallGrant::Revoked) {
            continue;
        }
        let Some((program, function)) = target.program_id().zip(kernel.entry_name(target)) else {
            return Err(CheckpointError::Corrupt("cannot identify revoked entry".into()));
        };
        denied.push(EntryDenialCheckpoint { program, function: function.to_owned() });
    }
    denied.sort_unstable();
    Ok(denied)
}

fn restore_entry_denials(
    kernel: &crate::Kernel,
    restored_id: u64,
    slot: &mut crate::Slot,
    denied: &[EntryDenialCheckpoint],
) -> Result<(), CheckpointError> {
    use crate::triggers::Target;
    let mut seen = std::collections::BTreeSet::new();
    for entry in denied {
        if !crate::entries::valid_entry_name(&entry.function) || !seen.insert(entry) {
            return Err(CheckpointError::Corrupt("invalid or duplicate entry denial".into()));
        }
        let Some(mut target) = kernel.resolve(entry.program, &entry.function) else {
            if entry.program == crate::entries::KERNEL_ID {
                return Err(CheckpointError::Corrupt("unknown denied kernel entry".into()));
            }
            slot.unbound_denials.push(entry.clone());
            continue;
        };
        // The candidate kernel id is not published until every slot validates.
        match &mut target {
            Target::Function(f) => f.kernel = restored_id,
            Target::Kernel(b) => slot.blocked |= b.bit(),
            _ => return Err(CheckpointError::Corrupt("denial is not a named entry".into())),
        }
        slot.grants.push((target, crate::entries::CallGrant::Revoked));
    }
    Ok(())
}

/// Read the contract-configured Triggers (definitions, identity, lifecycle counters
/// and recipe descriptors) out of a live Kernel. Legacy slots and ephemeral
/// locks/tokens/threads never cross the boundary.
pub fn export_kernel(kernel: &crate::Kernel) -> Result<KernelCheckpoint, CheckpointError> {
    export_kernel_with_prefix(kernel, |_| Ok(None))
}

/// Resolve a point against the Host's own archive. The same point can have
/// stamps from multiple archives or be shared by several Trigger generations.
pub(crate) fn export_kernel_with_prefix(
    kernel: &crate::Kernel,
    mut stored: impl FnMut(&Arc<crate::prompt::CachePoint>) -> Result<Option<i64>, CheckpointError>,
) -> Result<KernelCheckpoint, CheckpointError> {
    let mut slots = Vec::new();
    for (index, slot) in kernel.slots.iter().enumerate() {
        let Some(config) = &slot.config else { continue };
        // Recovery discards a parked replacement. Give that cancellation
        // its own revision so a pre-restart writer cannot target a different
        // edit with the same version. The live slot is still draining.
        let version = match &slot.pending {
            Some((_, latest)) => latest.next().ok_or_else(|| {
                CheckpointError::Corrupt("cannot cancel pending edit: config version overflow".into())
            })?,
            None => slot.version,
        };
        let runtime = &slot.runtime;
        // Interrupt a started confirmation without replaying it. If its
        // fire budget is already spent, the ordinary final-turn settlement
        // must release the slot on restore, including lifecycle.grace turns.
        let interrupt_confirmation = slot.state == crate::State::InGrace
            && !crate::triggers::exhausted(slot) && !crate::triggers::single_round(slot);
        let mut saved = SlotCheckpoint {
            slot: index, generation: slot.generation, ring: ring_checkpoint(slot.ring), rights: slot.rights.bits(),
            denied_entries: entry_denials(kernel, slot)?,
            config: config.to_value(), version: version.get(), fires: slot.fires, last_fire_us: slot.last_fire_us,
            created_at_us: slot.created_at_us, updated_at_us: slot.updated_at_us,
            paused: slot.paused,
            pending_grace: slot.state == crate::State::PendingGrace,
            stopped: slot.stopped || interrupt_confirmation || slot.state == crate::State::Draining
                || (slot.state == crate::State::Vacant && slot.terminal.is_none()),
            naturally_ended: slot.state == crate::State::Vacant && slot.terminal.is_none(),
            run_revoked: slot.run_revoked,
            terminal: slot.terminal.map(|t| t.as_str().to_owned()),
            terminal_at: slot.terminal_at,
            runtime: RuntimeCheckpoint { base: runtime.base, tick: runtime.tick, matched: runtime.matched, cooldown_until: runtime.cooldown_until, last: runtime.last, owed: runtime.owed, spent: runtime.spent, owed_due: runtime.owed_due.iter().copied().collect(), pending_due: runtime.pending_due, trailing_due: runtime.trailing_due, opportunities: runtime.opportunities, ticks_skipped: runtime.ticks_skipped, ticks_coalesced: runtime.ticks_coalesced, ticks_admission_refused: runtime.ticks_admission_refused, pending_event: runtime.pending_offer.as_ref().map(|pending| { let (source, name) = match &pending.event { crate::triggers::Event::ConditionNamed { name, .. } => ("condition", Some(name.clone())), crate::triggers::Event::Condition(_) => ("condition", None), crate::triggers::Event::Signal { name } => ("signal", Some(name.clone())), crate::triggers::Event::ExternalChannel { channel } => ("external", Some(channel.clone())), crate::triggers::Event::External => ("external", None), _ => ("event", None) }; PendingEventCheckpoint { source: source.to_owned(), name, opportunity_us: pending.opportunity_us, first_refused_us: pending.first_refused_us, attempts: pending.attempts, superseded: pending.superseded, deadline_us: pending.deadline_us, last_reason: pending.last_reason.to_owned() } }), event_offered: runtime.event_offered, event_admitted: runtime.event_admitted, event_merged: runtime.event_merged, event_dropped: runtime.event_dropped },
            recipe: match &slot.recipe {
                Some(recipe) if slot.awaiting.is_none() => {
                    Some(recipe.checkpoint_export(stored(&recipe.point)?))
                }
                _ => None,
            },
        };
        if slot.awaiting.is_some() {
            // The issuing turn will not be replayed, so this reservation can
            // never commit on restart. Keep the consumed generation to prevent
            // old handles and grants from addressing the next occupant.
            saved.terminal = Some(crate::contract::Status::Revoked.as_str().to_owned());
            saved.terminal_at = kernel.clock;
            saved.rights = 0;
            saved.paused = false;
            saved.pending_grace = false;
            saved.runtime = RuntimeCheckpoint::default();
        }
        slots.push(saved);
    }
    Ok(KernelCheckpoint { kernel_id: kernel.id, capacity: kernel.slots.len(), sequence: kernel.sequence, clock: kernel.clock, slots })
}

/// Restore definitions/identities/counters into a fresh Kernel. No old round,
/// pending replacement, queue, recipe anchor or token is restored; all restored
/// running contract instances come back paused until the host explicitly resumes
/// them. Terminal (revoked/expired/exhausted) instances stay terminal.
pub fn restore_kernel(kernel: &mut crate::Kernel, cp: &KernelCheckpoint) -> Result<Vec<HandleCheckpoint>, CheckpointError> {
    restore_kernel_checked(kernel, cp, |_| Ok(())).map(|(handles, ())| handles)
}

/// Check host-owned references against the parsed candidate before replacing
/// the kernel. The host and the kernel see exactly the same validated slots.
pub(crate) fn restore_kernel_checked<T>(
    kernel: &mut crate::Kernel,
    cp: &KernelCheckpoint,
    check: impl FnOnce(&[crate::Slot]) -> Result<T, CheckpointError>,
) -> Result<(Vec<HandleCheckpoint>, T), CheckpointError> {
    if cp.capacity != kernel.slots.len() {
        return Err(CheckpointError::Corrupt(format!("checkpoint kernel slot capacity {} does not match configured {}", cp.capacity, kernel.slots.len())));
    }
    let mut fresh = vec![crate::Slot::default(); cp.capacity];
    let mut restored_owed_total = 0u64;
    for sc in &cp.slots {
        if sc.slot >= fresh.len() || fresh[sc.slot].generation != 0 { return Err(CheckpointError::Corrupt("invalid or duplicate checkpoint slot".to_owned())); }
        if sc.generation == 0 { return Err(CheckpointError::Corrupt("restored slot has zero generation".to_owned())); }
        let ring = parse_ring(&sc.ring).ok_or_else(|| CheckpointError::Corrupt("unknown ring in checkpoint".to_owned()))?;
        let config = crate::contract::TriggerConfig::from_value(&sc.config).map_err(|e| CheckpointError::Corrupt(format!("invalid recovered TriggerConfig: {e}")))?;
        if let Err(violations) = crate::contract::validate::validate(&config) { return Err(CheckpointError::Corrupt(format!("recovered TriggerConfig violates contract: {violations:?}"))); }
        let version = crate::contract::ConfigVersion::new(sc.version).ok_or_else(|| CheckpointError::Corrupt("restored config version 0".to_owned()))?;
        let terminal = match &sc.terminal {
            Some(s) => Some(
                crate::contract::Status::ALL
                    .iter()
                    .copied()
                    .find(|status| status.as_str() == s)
                    .ok_or_else(|| CheckpointError::Corrupt(format!("unknown terminal status: {s}")))?,
            ),
            None => None,
        };
        let needs_cancellation = config.target.kind != crate::contract::config::TargetKind::Llm;
        // Validate catch-up debt before rebuilding anything: legacy snapshots
        // can carry owed > 0 with an empty owed_due list, which is expanded
        // below. Never trust a numeric count from the file without first
        // checking it against the schedule, fire budget and hard format
        // ceilings.
        let catch_up = config.schedule.missed == crate::contract::config::Missed::CatchUp;
        let owed = u64::from(sc.runtime.owed);
        let owed_due_len = sc.runtime.owed_due.len() as u64;
        if !catch_up {
            if sc.runtime.owed != 0 || !sc.runtime.owed_due.is_empty() {
                return Err(CheckpointError::Corrupt(format!(
                    "trigger slot {} has catch-up debt for a non-catch_up schedule",
                    sc.slot
                )));
            }
        } else {
            if owed > MAX_RESTORED_OWED_DUE || owed_due_len > MAX_RESTORED_OWED_DUE {
                return Err(CheckpointError::Corrupt(format!(
                    "trigger slot {} catch-up debt {owed} (owed_due {owed_due_len}) exceeds the format limit {MAX_RESTORED_OWED_DUE}",
                    sc.slot
                )));
            }
            if owed > 0 {
                let max_catch_up = u64::from(config.schedule.max_catch_up.unwrap_or(1));
                let remaining_fires = config
                    .limits
                    .max_fires
                    .map(|n| u64::from(n).saturating_sub(sc.fires))
                    .unwrap_or(u64::MAX);
                if owed > max_catch_up || owed > remaining_fires {
                    return Err(CheckpointError::Corrupt(format!(
                        "trigger slot {} catch-up debt {owed} exceeds max_catch_up {max_catch_up} or remaining fires {remaining_fires}",
                        sc.slot
                    )));
                }
            }
            if !sc.runtime.owed_due.is_empty() && owed_due_len != owed {
                return Err(CheckpointError::Corrupt(format!(
                    "trigger slot {} catch-up debt {owed} does not match {} owed_due entries",
                    sc.slot,
                    sc.runtime.owed_due.len()
                )));
            }
            restored_owed_total = restored_owed_total.saturating_add(owed);
            if restored_owed_total > MAX_RESTORED_OWED_DUE_TOTAL {
                return Err(CheckpointError::Corrupt(format!(
                    "restored catch-up debt total exceeds the format limit {MAX_RESTORED_OWED_DUE_TOTAL}"
                )));
            }
        }
        let config = Arc::new(config);
        let slot = &mut fresh[sc.slot];
        restore_entry_denials(kernel, cp.kernel_id, slot, &sc.denied_entries)?;
        slot.generation = sc.generation; slot.ring = ring; slot.rights = Rights::from_bits(sc.rights);
        slot.activate_config(config, version);
        slot.fires = sc.fires;
        slot.last_fire_us = sc.last_fire_us;
        slot.created_at_us = sc.created_at_us;
        slot.updated_at_us = sc.updated_at_us;
        slot.run_revoked = sc.run_revoked;
        slot.stopped = sc.stopped;
        slot.paused = terminal.is_none() && !sc.naturally_ended;
        slot.terminal = terminal; slot.terminal_at = sc.terminal_at;
        slot.state = if sc.naturally_ended {
            if !sc.stopped || sc.pending_grace || terminal.is_some() || slot.rights.contains(Rights::FIRE) {
                return Err(CheckpointError::Corrupt("inconsistent natural end in trigger checkpoint".to_owned()));
            }
            crate::State::Vacant
        } else if sc.pending_grace {
            if sc.stopped || terminal.is_some() {
                return Err(CheckpointError::Corrupt("a stopped trigger cannot owe Grace".to_owned()));
            }
            crate::State::PendingGrace
        } else if terminal.is_some() {
            crate::State::Vacant
        } else {
            crate::State::Running
        };
        slot.cancellation = needs_cancellation.then(Default::default);
        let mut owed_due: std::collections::VecDeque<u64> = sc.runtime.owed_due.iter().copied().collect();
        if owed_due.is_empty() && sc.runtime.owed > 0 {
            owed_due.extend(std::iter::repeat(sc.runtime.base).take(sc.runtime.owed as usize));
        }
        slot.runtime = crate::triggers::ConfigRuntime { base: sc.runtime.base, tick: sc.runtime.tick, matched: sc.runtime.matched, cooldown_until: sc.runtime.cooldown_until, last: sc.runtime.last, owed: sc.runtime.owed, owed_due, spent: sc.runtime.spent, opportunities: sc.runtime.opportunities, ticks_skipped: sc.runtime.ticks_skipped, ticks_coalesced: sc.runtime.ticks_coalesced, ticks_admission_refused: sc.runtime.ticks_admission_refused, pending_due: sc.runtime.pending_due, trailing_due: sc.runtime.trailing_due, pending_offer: None, event_offered: sc.runtime.event_offered, event_admitted: sc.runtime.event_admitted, event_merged: sc.runtime.event_merged, event_dropped: sc.runtime.event_dropped.saturating_add(u64::from(sc.runtime.pending_event.is_some())) };
        slot.last_error = None; // free-form model/provider errors never enter a checkpoint
    }
    let checked = check(&fresh)?;
    kernel.id = cp.kernel_id;
    kernel.sequence = cp.sequence;
    kernel.clock = cp.clock;
    kernel.slots = fresh;
    kernel.scheduler_slots.clear();
    kernel.subscriptions = Default::default();
    kernel.events.clear();
    kernel.event_notices.clear();
    kernel.inflight.clear();
    let mut handles = Vec::new();
    for sc in &cp.slots {
        // No permit crosses a restart. A last fire interrupted before its
        // completion must release the generation just as a returned turn does.
        kernel.settle_fire_limit(sc.slot, cp.clock);
        kernel.index_scheduler_slot(sc.slot);
        kernel.index_subscription(sc.slot);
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
    Ok((handles, checked))
}

/// Early explicit resume of a restored Trigger. Only an instance that was
/// paused by recovery (or was already paused) can resume; stopped, revoked,
/// expired, exhausted and draining terminal states cannot be resurrected.
pub fn resume_restored_trigger(kernel: &mut crate::Kernel, h: crate::Handle) -> bool {
    if h.kernel != kernel.id { return false; }
    let Some(slot) = kernel.slots.get_mut(h.slot).filter(|s| s.generation == h.generation) else { return false; };
    // The report is historical. Only a restore sets this pause on a
    // contract slot. Replaying the report must not undo a later tg pause.
    if !slot.paused
        || !matches!(slot.state, crate::State::Running | crate::State::PendingGrace)
        || slot.stopped || slot.terminal.is_some() || slot.pending.is_some()
        || slot.awaiting.is_some() || crate::triggers::exhausted(slot) || crate::triggers::single_round(slot)
    {
        return false;
    }
    let Some(config) = slot.config.clone() else { return false; };
    if config.limits.expires_at_us.is_some_and(|at| kernel.clock >= at) { return false; }
    slot.paused = false;
    if !config.lifecycle.enabled {
        let mut next = (*config).clone();
        next.lifecycle.enabled = true;
        slot.activate_config(Arc::new(next), slot.version);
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
        CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_FAILED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: plain Win32 query calls; the handle is closed on every path that
    // opened one. Waiting with a zero timeout observes the process object's
    // signaled state directly, so a process that deliberately exits with the
    // conventional STILL_ACTIVE value (259) is still classified as dead.
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if handle.is_null() {
            return Some(GetLastError() != ERROR_INVALID_PARAMETER);
        }
        let state = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        match state {
            WAIT_OBJECT_0 => Some(false),
            WAIT_TIMEOUT => Some(true),
            WAIT_FAILED => None,
            _ => None,
        }
    }
}

#[cfg(all(test, windows))]
mod process_alive_tests {
    use super::process_alive;

    #[test]
    fn current_process_is_alive() {
        assert_eq!(process_alive(std::process::id()), Some(true));
    }

    #[test]
    fn an_invalid_pid_is_dead() {
        assert_eq!(process_alive(u32::MAX), Some(false));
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

#[cfg(unix)]
fn file_identity(file: &File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn file_identity(file: &File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // SAFETY: the handle stays valid for the call and `info` is a writable,
    // zero-initialized BY_HANDLE_FILE_INFORMATION filled by the OS.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some((info.dwVolumeSerialNumber, index))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(file: &File) -> Option<()> {
    let _ = file;
    None
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::process::{Child, Command, Stdio};
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> (PathBuf, PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hr-checkpoint-lock-{tag}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        (dir, path)
    }

    // A shared OS lock keeps the marker text readable while still conflicting
    // with the exclusive lock a second owner must acquire. That is the exact
    // state in which the old PID-only protocol reads a dead PID and deletes
    // the live marker; the OS-lock protocol must refuse it instead.
    fn held_readable_os_lock(lock_path: &Path, pid: u32) -> File {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .unwrap();
        writeln!(file, "{pid}").unwrap();
        file.sync_all().unwrap();
        file.try_lock_shared().expect("fixture holds the OS lock");
        file
    }

    // An exclusive OS lock blocks other handles from reading the marker on
    // Windows; read it through the owning store's handle instead.
    fn marker_text(store: &mut CheckpointStore) -> String {
        store.lock.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        store.lock.read_to_string(&mut text).unwrap();
        text.trim().to_owned()
    }

    #[test]
    fn a_dead_pid_marker_with_a_live_os_lock_refuses_a_second_owner() {
        let (dir, path) = scratch("dead-pid-live-lock");
        let lock_path = CheckpointStore::lock_path_for(&path);
        let holder = held_readable_os_lock(&lock_path, u32::MAX);
        match CheckpointStore::open(&path) {
            Err(CheckpointError::Locked(at)) => assert!(at.contains("state.json.lock")),
            Ok(_) => panic!(
                "a lock held by an OS file lock must not be reclaimed from its stale PID text"
            ),
            Err(other) => panic!("expected Locked, got {other:?}"),
        }
        assert!(
            lock_path.exists(),
            "a refused acquisition must leave the owner's lock marker in place"
        );
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap().trim(),
            u32::MAX.to_string()
        );
        drop(holder);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_process_marker_without_an_os_owner_is_reclaimed() {
        let (dir, path) = scratch("dead-pid-reclaim");
        let lock_path = CheckpointStore::lock_path_for(&path);
        fs::write(&lock_path, format!("{}\n", u32::MAX)).unwrap();
        let mut store =
            CheckpointStore::open(&path).expect("dead process leftover can be reopened");
        assert_eq!(marker_text(&mut store), std::process::id().to_string());
        drop(store);
        assert!(
            !lock_path.exists(),
            "clean Drop removes its own lock marker"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_owner_refuses_a_second_store_until_drop() {
        let (dir, path) = scratch("live-owner");
        let lock_path = CheckpointStore::lock_path_for(&path);
        let mut first = CheckpointStore::open(&path).unwrap();
        assert_eq!(marker_text(&mut first), std::process::id().to_string());
        assert!(matches!(
            CheckpointStore::open(&path),
            Err(CheckpointError::Locked(_))
        ));
        drop(first);
        assert!(!lock_path.exists());
        let second = CheckpointStore::open(&path).expect("dropped owner releases the lock");
        drop(second);
        assert!(!lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn stop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.stop();
        }
    }

    // Spawned as a real second live process by the regression below; a direct
    // run without the guard variable returns immediately.
    #[test]
    fn live_pid_marker_helper() {
        if std::env::var_os("HR_CHECKPOINT_LOCK_LIVE_HELPER").is_none() {
            return;
        }
        loop {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    fn a_live_other_pid_marker_without_an_os_owner_refuses_and_is_preserved() {
        let (dir, path) = scratch("live-pid-marker");
        let lock_path = CheckpointStore::lock_path_for(&path);
        let mut helper = ChildGuard(Some(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "checkpoint::lock_tests::live_pid_marker_helper",
                    "--nocapture",
                ])
                .env("HR_CHECKPOINT_LOCK_LIVE_HELPER", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn live marker helper"),
        ));
        let pid = helper.0.as_ref().unwrap().id();
        assert_eq!(
            process_alive(pid),
            Some(true),
            "helper must be a live process"
        );
        let original = format!("{pid}\n");
        fs::write(&lock_path, &original).unwrap();
        match CheckpointStore::open(&path) {
            Err(CheckpointError::Locked(_)) => {}
            Ok(_) => panic!("a marker naming another live process must not be reclaimed"),
            Err(other) => panic!("expected Locked, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            original,
            "a live legacy owner's marker must stay byte-identical"
        );
        helper.stop();
        let mut store = CheckpointStore::open(&path)
            .expect("the same marker becomes reclaimable once its PID is dead");
        assert_eq!(marker_text(&mut store), std::process::id().to_string());
        drop(store);
        assert!(
            !lock_path.exists(),
            "clean Drop removes its own lock marker"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_self_pid_marker_without_an_os_owner_is_reclaimed() {
        let (dir, path) = scratch("self-pid-reclaim");
        let lock_path = CheckpointStore::lock_path_for(&path);
        fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
        let mut store = CheckpointStore::open(&path)
            .expect("this process's residual PID marker is reclaimable");
        assert_eq!(marker_text(&mut store), std::process::id().to_string());
        drop(store);
        assert!(!lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_marker_without_an_os_owner_is_reclaimed() {
        let (dir, path) = scratch("empty-marker");
        let lock_path = CheckpointStore::lock_path_for(&path);
        fs::write(&lock_path, "").unwrap();
        let mut store =
            CheckpointStore::open(&path).expect("an empty residual marker is reclaimable");
        assert_eq!(marker_text(&mut store), std::process::id().to_string());
        drop(store);
        assert!(!lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unparsable_marker_without_an_os_owner_is_refused_and_preserved() {
        let (dir, path) = scratch("unparsable-marker");
        let lock_path = CheckpointStore::lock_path_for(&path);
        let original = "unknown-owner\n";
        fs::write(&lock_path, original).unwrap();
        match CheckpointStore::open(&path) {
            Err(CheckpointError::Locked(_)) => {}
            Ok(_) => panic!("a non-empty marker that is not a PID must not be reclaimed"),
            Err(other) => panic!("expected Locked, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unlinked_or_replaced_marker_is_not_claimed_through_a_stale_handle() {
        let (dir, path) = scratch("stale-inode");
        let lock_path = CheckpointStore::lock_path_for(&path);
        let mut old = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        old.try_lock().unwrap();
        writeln!(old, "{}", std::process::id()).unwrap();
        // The old owner unlinks the path while this handle still names the old inode.
        fs::remove_file(&lock_path).unwrap();
        assert!(
            !CheckpointStore::lock_path_is_owned(&lock_path, &old),
            "an unlinked inode must not own the missing path"
        );
        let mut replacement = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        writeln!(replacement, "{}", std::process::id()).unwrap();
        replacement.try_lock().unwrap();
        assert!(
            !CheckpointStore::lock_path_is_owned(&lock_path, &old),
            "a stale handle must not own the replacement marker"
        );
        assert!(
            CheckpointStore::lock_path_is_owned(&lock_path, &replacement),
            "the path's current locked inode matches"
        );
        drop(replacement);
        drop(old);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_first_open_has_one_owner_and_drop_releases_the_marker() {
        let (dir, path) = scratch("concurrent-first-open");
        const THREADS: usize = 8;
        let start = Barrier::new(THREADS);
        let finish = Barrier::new(THREADS);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let path = &path;
                let start = &start;
                let finish = &finish;
                let tx = tx.clone();
                scope.spawn(move || {
                    start.wait();
                    let opened = CheckpointStore::open(path);
                    tx.send(opened.is_ok()).unwrap();
                    finish.wait();
                    drop(opened);
                });
            }
        });
        drop(tx);
        let results: Vec<bool> = rx.into_iter().collect();
        assert_eq!(results.len(), THREADS);
        assert_eq!(
            results.iter().filter(|won| **won).count(),
            1,
            "exactly one concurrent opener may own the marker"
        );
        let lock_path = CheckpointStore::lock_path_for(&path);
        assert!(
            !lock_path.exists(),
            "the winning Drop removed the marker after releasing its lock"
        );
        let mut next = CheckpointStore::open(&path).expect("a later opener owns a fresh marker");
        assert_eq!(marker_text(&mut next), std::process::id().to_string());
        drop(next);
        assert!(!lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bounded_read_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bounded_read_stops_after_limit_plus_one() {
        let mut source = Cursor::new(vec![b'x'; 100]);
        let bytes = read_bounded(&mut source, 64, 8).unwrap();
        assert_eq!(bytes.len(), 65, "a bounded read stops at max + 1 bytes");
        assert_eq!(
            source.position(),
            65,
            "the reader is not drained past the cap"
        );
    }

    #[test]
    fn checkpoint_stream_rejects_a_reader_past_the_limit() {
        let source = Cursor::new(vec![b'x'; 100]);
        match read_checkpoint_stream(source, 64, 8) {
            Err(CheckpointError::Corrupt(message)) => {
                assert_eq!(message, "checkpoint exceeds size bound")
            }
            other => panic!("expected a corrupt size-bound refusal, got {other:?}"),
        }
    }

    #[test]
    fn checkpoint_stream_accepts_the_exact_limit() {
        let source = Cursor::new(vec![b'x'; 64]);
        let bytes = read_checkpoint_stream(source, 64, 8).unwrap();
        assert_eq!(bytes, vec![b'x'; 64]);
    }

    #[test]
    fn restore_kernel_rejects_non_empty_owed_due_exceeding_catch_up_or_fire_budget() {
        use crate::contract::{
            TriggerConfig,
            config::{Missed, RenewMode, RpmClass, SourceKind, TargetKind},
        };
        let mut cfg = TriggerConfig::default();
        cfg.source.kind = SourceKind::Periodic;
        cfg.source.period_ms = Some(100);
        cfg.target.kind = TargetKind::Llm;
        cfg.lifecycle.renew_mode = RenewMode::Auto;
        cfg.limits.budget.rpm_class = RpmClass::Reserved;
        cfg.limits.max_fires = Some(3);
        cfg.limits.expires_at_us = Some(u64::MAX / 2);
        cfg.schedule.missed = Missed::CatchUp;
        cfg.schedule.max_catch_up = Some(2);

        let mut kernel = crate::Kernel::new(2);
        let _h = kernel
            .register_config(
                0,
                crate::Ring::Reactor,
                crate::Rights::ALL,
                std::sync::Arc::new(cfg),
                1_000,
            )
            .unwrap();
        let base_cp = export_kernel(&kernel).unwrap();

        // Case 1: owed_due.len() == 3 exceeds max_catch_up == 2 (within remaining_fires == 3).
        let mut over_catch_up = base_cp.clone();
        over_catch_up.slots[0].runtime.owed = 3;
        over_catch_up.slots[0].runtime.owed_due = vec![101_000, 201_000, 301_000];
        let mut target = crate::Kernel::new(2);
        let err = restore_kernel_checked(&mut target, &over_catch_up, |_| Ok(())).unwrap_err();
        assert!(
            matches!(err, CheckpointError::Corrupt(ref msg) if msg.contains("max_catch_up")),
            "got {err:?}"
        );

        // Case 2: owed_due.len() == 2 fits max_catch_up == 2, but exceeds remaining_fires == 1 (fires == 2 of 3).
        let mut over_fires = base_cp.clone();
        over_fires.slots[0].fires = 2;
        over_fires.slots[0].runtime.owed = 2;
        over_fires.slots[0].runtime.owed_due = vec![101_000, 201_000];
        let mut target2 = crate::Kernel::new(2);
        let err = restore_kernel_checked(&mut target2, &over_fires, |_| Ok(())).unwrap_err();
        assert!(
            matches!(err, CheckpointError::Corrupt(ref msg) if msg.contains("remaining fires")),
            "got {err:?}"
        );

        // Case 3: owed_due.len() == 2 fits both max_catch_up == 2 and remaining_fires == 2 (fires == 1 of 3).
        let mut valid = base_cp;
        valid.slots[0].fires = 1;
        valid.slots[0].runtime.owed = 2;
        valid.slots[0].runtime.owed_due = vec![101_000, 201_000];
        let mut target3 = crate::Kernel::new(2);
        restore_kernel_checked(&mut target3, &valid, |_| Ok(())).expect("valid owed_due restores");
    }
}
