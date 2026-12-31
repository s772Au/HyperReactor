//! Versioned recovery-fence checkpoint format for the single dynamic AnyMatching
//! ledger. Re-exported from `crate::checkpoint` so the public contract and
//! serialized layout stay at their original paths.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Optional AnyMatching recovery-fence snapshot format version. A checkpoint
/// without `host.any_fences` is a pre-fence snapshot and restores with no Any
/// fences. Unknown fence versions fail closed on decode and restore.
pub const ANY_FENCE_CHECKPOINT_VERSION: u32 = 1;
/// Hard format bounds for [`AnyFenceCheckpoint`]. They match the production
/// Host ledger (`task_limit=64`, `consumed_limit=4096`,
/// `quarantine_limit=64`), keeping a checkpointed guard set bounded. Restore
/// validates again against the live `LedgerLimits`; an over-limit snapshot is
/// rejected, never truncated.
pub const ANY_FENCE_MAX_TASKS: usize = 64;
pub const ANY_FENCE_MAX_CONSUMED_PER_TASK: usize = 4096;
pub const ANY_FENCE_MAX_QUARANTINE_PER_TASK: usize = 64;
pub const ANY_FENCE_MAX_PENDING: usize = 4096;
/// Serialized byte cap for the snapshot alone. The whole checkpoint remains
/// bounded by [`super::MAX_CHECKPOINT_BYTES`].
pub const ANY_FENCE_MAX_BYTES: usize = 20 * 1024 * 1024;

/// A TaskKey packed as `[scope, id]` (caller-supplied stable u64 hashes, never
/// raw task text).
pub type AnyFenceTaskKey = [u64; 2];
/// A tracking identity packed as `[namespace, object, generation]`.
pub type AnyFenceIdentity = [u64; 3];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnyFenceReasonCheckpoint {
    Uncertain,
    SuccessWithoutDeviceSuccess,
    NoDeviceReport,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyFenceQuarantineCheckpoint {
    pub member: AnyFenceIdentity,
    pub reason: AnyFenceReasonCheckpoint,
    pub since_us: u64,
}

/// One logical task's recovered fence entries. `consumed` keeps oldest-first
/// order so capacity recycling stays deterministic; `last_active_us` is
/// observational only (recovered fences do not idle-expire).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyFenceTaskCheckpoint {
    pub task: AnyFenceTaskKey,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed: Vec<AnyFenceIdentity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantined: Vec<AnyFenceQuarantineCheckpoint>,
    pub last_active_us: u64,
}

/// A lease that was still pending/in-flight when the checkpoint was saved. It
/// has no confirmed host receipt, so restore always turns it into an
/// `Uncertain` quarantine fence at [`AnyFenceCheckpoint::captured_us`], never
/// a release, re-reservation or replay.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyFencePendingCheckpoint {
    pub task: AnyFenceTaskKey,
    pub member: AnyFenceIdentity,
    pub expires_us: u64,
}

/// Bounded, versioned snapshot of the single dynamic AnyMatching task ledger.
/// It carries only numeric TaskKey/Identity hashes, states, reasons, times and
/// counts: no task text, candidate labels/bounds, frames or pixels.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnyFenceCheckpoint {
    pub version: u32,
    /// Host time at which pending leases in this snapshot were unresolved;
    /// restore uses it as their quarantine `since_us`.
    pub captured_us: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<AnyFenceTaskCheckpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<AnyFencePendingCheckpoint>,
}

/// Effective totals of a validated fence snapshot after pending leases become
/// uncertain quarantine entries. Pending that overlaps a quarantined member of
/// the same task does not create a second member.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnyFenceSummary {
    pub tasks: usize,
    pub consumed: usize,
    pub quarantined: usize,
    pub pending: usize,
}

impl AnyFenceCheckpoint {
    /// Format and integrity checks only. The dynamic ledger additionally
    /// validates counts against its live `LedgerLimits` before replacing any
    /// state.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != ANY_FENCE_CHECKPOINT_VERSION {
            return Err(format!(
                "unsupported AnyMatching fence version {} (expected {})",
                self.version, ANY_FENCE_CHECKPOINT_VERSION
            ));
        }
        if self.tasks.len() > ANY_FENCE_MAX_TASKS {
            return Err(format!(
                "AnyMatching fence task count {} exceeds limit {}",
                self.tasks.len(),
                ANY_FENCE_MAX_TASKS
            ));
        }
        if self.pending.len() > ANY_FENCE_MAX_PENDING {
            return Err(format!(
                "AnyMatching fence pending count {} exceeds limit {}",
                self.pending.len(),
                ANY_FENCE_MAX_PENDING
            ));
        }
        let mut seen_tasks: BTreeSet<AnyFenceTaskKey> = BTreeSet::new();
        let mut quarantined: BTreeMap<AnyFenceTaskKey, BTreeSet<AnyFenceIdentity>> =
            BTreeMap::new();
        for task in &self.tasks {
            if !seen_tasks.insert(task.task) {
                return Err("AnyMatching fence contains a duplicate task key".to_owned());
            }
            if task.consumed.len() > ANY_FENCE_MAX_CONSUMED_PER_TASK {
                return Err(format!(
                    "AnyMatching fence consumed count {} exceeds per-task limit {}",
                    task.consumed.len(),
                    ANY_FENCE_MAX_CONSUMED_PER_TASK
                ));
            }
            if task.quarantined.len() > ANY_FENCE_MAX_QUARANTINE_PER_TASK {
                return Err(format!(
                    "AnyMatching fence quarantine count {} exceeds per-task limit {}",
                    task.quarantined.len(),
                    ANY_FENCE_MAX_QUARANTINE_PER_TASK
                ));
            }
            if task.consumed.is_empty() && task.quarantined.is_empty() {
                return Err(
                    "AnyMatching fence task entry has no consumed or quarantined members"
                        .to_owned(),
                );
            }
            let mut consumed_seen: BTreeSet<AnyFenceIdentity> = BTreeSet::new();
            for id in &task.consumed {
                if !consumed_seen.insert(*id) {
                    return Err(
                        "AnyMatching fence contains a duplicate consumed identity".to_owned()
                    );
                }
            }
            let members = quarantined.entry(task.task).or_default();
            for entry in &task.quarantined {
                if !members.insert(entry.member) {
                    return Err(
                        "AnyMatching fence contains a duplicate quarantined identity".to_owned(),
                    );
                }
            }
        }
        let mut seen_pending: BTreeSet<(AnyFenceTaskKey, AnyFenceIdentity)> = BTreeSet::new();
        let mut pending_tasks: BTreeSet<AnyFenceTaskKey> = BTreeSet::new();
        for entry in &self.pending {
            if !seen_pending.insert((entry.task, entry.member)) {
                return Err("AnyMatching fence contains a duplicate pending lease".to_owned());
            }
            pending_tasks.insert(entry.task);
            quarantined
                .entry(entry.task)
                .or_default()
                .insert(entry.member);
        }
        let total_tasks: BTreeSet<AnyFenceTaskKey> =
            seen_tasks.union(&pending_tasks).copied().collect();
        if total_tasks.len() > ANY_FENCE_MAX_TASKS {
            return Err(format!(
                "AnyMatching fence names {} task keys including pending leases, limit {}",
                total_tasks.len(),
                ANY_FENCE_MAX_TASKS
            ));
        }
        if let Some((_, members)) = quarantined
            .iter()
            .find(|(_, members)| members.len() > ANY_FENCE_MAX_QUARANTINE_PER_TASK)
        {
            return Err(format!(
                "AnyMatching fence task has {} quarantined or pending members, limit {}",
                members.len(),
                ANY_FENCE_MAX_QUARANTINE_PER_TASK
            ));
        }
        self.validate_serialized_size()?;
        Ok(())
    }

    /// Checks the serialized byte cap for this snapshot.
    fn validate_serialized_size(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| format!("AnyMatching fence cannot be serialized: {e}"))?;
        if bytes.len() > ANY_FENCE_MAX_BYTES {
            return Err(format!(
                "AnyMatching fence serialized size {} exceeds limit {}",
                bytes.len(),
                ANY_FENCE_MAX_BYTES
            ));
        }
        Ok(())
    }

    /// Effective fence totals after pending leases become uncertain quarantine
    /// entries. Intended for recovery reports and diagnostics.
    pub fn summary(&self) -> AnyFenceSummary {
        let mut tasks: BTreeMap<AnyFenceTaskKey, BTreeSet<AnyFenceIdentity>> = BTreeMap::new();
        let mut consumed = 0;
        for task in &self.tasks {
            consumed += task.consumed.len();
            let members = tasks.entry(task.task).or_default();
            members.extend(task.quarantined.iter().map(|entry| entry.member));
        }
        for entry in &self.pending {
            tasks.entry(entry.task).or_default().insert(entry.member);
        }
        AnyFenceSummary {
            tasks: tasks.len(),
            consumed,
            quarantined: tasks.values().map(BTreeSet::len).sum(),
            pending: self.pending.len(),
        }
    }
}
