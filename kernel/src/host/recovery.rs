//! Host-side checkpoint capture and fail-closed restart recovery (P08 / G-06).
//!
//! Only persistent definitions, counters and authority cross a restart. Live
//! rounds, macro invocations, program workers, device effects, threads and
//! tickets are represented by redacted descriptors and reported once as
//! interrupted/abandoned/uncertain. They are never restored, retried or replayed.

use super::round::{RoundId, RoundKind};
use super::config::HostConfig;
use super::Host;
use crate::checkpoint::{
    AnyFenceSummary, ArchiveRef, CheckpointPayload, HandleCheckpoint, HostCheckpoint,
    MacroBindingCheckpoint, DeviceRecord, PendingCheckpoint, PendingItem, SCHEMA_VERSION,
};
use crate::Handle;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(feature = "sqlite")]
use std::time::Duration;

/// Host API view of one restart. `interrupted`/`abandoned`/`uncertain` each
/// contain every pending descriptor from the recovered checkpoint exactly once.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub recovered: bool,
    pub schema_version: u32,
    pub revision: u64,
    pub saved_at_us: u64,
    pub archive_visible_version: i64,
    /// Always `paused` in schema v1: restored live Triggers wait for explicit resume.
    pub restart_policy: String,
    pub restored_configs: usize,
    pub restored_permissions: usize,
    pub restored_macros: usize,
    pub restored_macro_grants: usize,
    /// Effective AnyMatching recovery fences retained by this restore. Counts
    /// are distinct task keys, consumed identities, quarantined members
    /// (including pending leases converted to uncertain quarantine) and the
    /// number of pending lease entries that produced them. All zero when the
    /// checkpoint has no `host.any_fences` snapshot.
    #[serde(default)]
    pub restored_any_tasks: usize,
    #[serde(default)]
    pub restored_any_consumed: usize,
    #[serde(default)]
    pub restored_any_quarantined: usize,
    #[serde(default)]
    pub restored_any_pending: usize,
    pub restored_triggers: Vec<HandleCheckpoint>,
    pub paused_triggers: Vec<HandleCheckpoint>,
    pub interrupted: Vec<PendingItem>,
    pub abandoned: Vec<PendingItem>,
    pub uncertain: Vec<PendingItem>,
}

/// Fixed display tail for the opt-in read-only persisted receipt projection.
/// This is NOT a persistence, validity or runtime-receipt limit. A valid durable
/// checkpoint may contain the 256-record settled history plus outstanding
/// pending/possible records; the raw persisted count can therefore exceed 256
/// and even this display tail. total/omitted make any tail omission explicit.
pub const PERSISTED_DEVICE_RECEIPTS_DISPLAY_LIMIT: usize = 512;

/// Read-only bounded tail projection of raw persisted device-record entries.
/// records are the last up to 512 entries in stored order (not time-sorted
/// and not a chronological claim); total/omitted account for every raw entry.
/// These are serde/checkpoint-shaped audit records, not runtime device receipts
/// after recovery: Pending is not reclassified and no receipt identity or
/// authorization validation or replay is performed here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedDeviceReceipts {
    pub total: usize,
    pub returned: usize,
    pub omitted: usize,
    pub records: Vec<DeviceRecord>,
}

impl PersistedDeviceReceipts {
    fn from_raw(records: &[DeviceRecord]) -> Self {
        let total = records.len();
        let start = total.saturating_sub(PERSISTED_DEVICE_RECEIPTS_DISPLAY_LIMIT);
        let tail = records[start..].to_vec();
        let returned = tail.len();
        let omitted = total - returned;
        Self { total, returned, omitted, records: tail }
    }
}

/// Result of a pure read-only recovery inspection: same report shape as a
/// restored Host plus the paused/live status rows derived from the checkpoint.
/// Raw persisted device receipts are exposed only by the opt-in CLI flag; this
/// field is a bounded stored-order projection and does not alter report.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryInspection { pub report: RecoveryReport, pub before: serde_json::Value, pub persisted_device_receipts: PersistedDeviceReceipts }

/// Shared classification used by live restore and read-only inspection so a
/// pending descriptor appears exactly once and is never replayed.
fn report_for_checkpoint(cp: &CheckpointPayload, restored_triggers: Vec<HandleCheckpoint>, paused_triggers: Vec<HandleCheckpoint>, archive_visible_version: i64) -> RecoveryReport {
    let any = cp.host.any_fences.as_ref().map_or_else(AnyFenceSummary::default, |fences| fences.summary());
    let mut report = RecoveryReport {
        recovered: true, schema_version: cp.schema_version, revision: cp.revision, saved_at_us: cp.saved_at_us,
        archive_visible_version, restart_policy: "pause".to_owned(),
        restored_configs: cp.harness.configs.len(), restored_permissions: cp.permissions.grants.len(),
        restored_macros: cp.macros.registry.entries.len(), restored_macro_grants: cp.macros.grants.grants.len(),
        restored_any_tasks: any.tasks, restored_any_consumed: any.consumed,
        restored_any_quarantined: any.quarantined, restored_any_pending: any.pending,
        restored_triggers, paused_triggers,
        interrupted: Vec::new(), abandoned: Vec::new(), uncertain: Vec::new(),
    };
    for item in cp.pending.model_rounds.clone() { report.interrupted.push(item); }
    for item in cp.pending.program_invocations.clone() { report.abandoned.push(item); }
    for item in cp.pending.macro_invocations.clone() { report.abandoned.push(item); }
    for item in cp.pending.device_effects.clone() { report.uncertain.push(item); }
    for item in cp.pending.dispatches.clone() {
        match item.kind.as_str() {
            "model_request" | "macro_model_step" => report.interrupted.push(item),
            "program_request" | "macro_invocation" => report.abandoned.push(item),
            _ => report.uncertain.push(item),
        }
    }
    if let Some(item) = cp.pending.step_write_ahead.clone() { report.uncertain.push(item); }
    report
}

pub(crate) fn hc(h: Handle) -> HandleCheckpoint { HandleCheckpoint { kernel: h.kernel, slot: h.slot, generation: h.generation } }
fn handle(h: &HandleCheckpoint) -> Handle { Handle { kernel: h.kernel, slot: h.slot, generation: h.generation } }

// A binding can make a tool callable. Only the original system services are
// durable. No custom alias, recycled slot or edited target inherits a route.
fn builtin_matches(live: &crate::Slot, program: u64) -> bool {
    let Some(c) = &live.config else { return false };
    live.generation == 1 && live.ring == crate::Ring::System
        && live.terminal.is_none() && !live.stopped && live.awaiting.is_none()
        && !live.run_revoked && live.rights.contains(crate::Rights::RUN | crate::Rights::FIRE)
        && live.state == crate::State::Running
        && c.source.kind == crate::contract::config::SourceKind::Signal && c.source.is_call_only()
        && c.target.kind == crate::contract::config::TargetKind::Program
        && c.target.program.as_ref().is_some_and(|p| {
            p.id == program && p.function == "click" && p.version.is_none()
        })
}

fn restore_with_tools(
    config: &HostConfig,
    kernel: &mut crate::Kernel,
    cp: &CheckpointPayload,
) -> Result<(Vec<HandleCheckpoint>, BTreeMap<String, Handle>), String> {
    use crate::checkpoint::CheckpointError::Corrupt;
    let (handles, mut bindings) = crate::checkpoint::restore_kernel_checked(kernel, &cp.kernel, |slots| {
        let mut bindings = BTreeMap::new();
        if !config.tools.enabled || config.concurrency.slots < 3 {
            return Ok(bindings);
        }
        let expected_builtins = super::builtin_tool_slots(config);
        for (name, entry) in &cp.host.builtin_tools {
            let Some(&(_, program, slot)) = expected_builtins
                .iter()
                .find(|&&(key, _, _)| key == name) else {
                return Err(Corrupt("unknown built-in tool binding in checkpoint".to_owned()));
            };
            let expected = Handle { kernel: cp.kernel.kernel_id, slot, generation: 1 };
            if handle(entry) != expected || !slots.get(slot).is_some_and(|s| builtin_matches(s, program)) {
                return Err(Corrupt(format!("checkpoint tool binding {name} does not match the configured service")));
            }
            bindings.insert(name.clone(), expected);
        }
        Ok(bindings)
    }).map_err(|e| e.to_string())?;
    // A validated service can retire as its interrupted last fire settles.
    bindings.retain(|_, h| kernel.lookup(*h).is_some());
    Ok((handles, bindings))
}

pub(crate) fn normalized_path(raw: &str) -> String {
    let path = Path::new(raw);
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved.to_string_lossy().replace('\\', "/").to_ascii_lowercase()
}

/// Collect only redacted descriptors of work that is currently pending. A
/// checkpoint stores these but recovery never rehydrates their bodies.
pub fn pending_descriptors(host: &Host) -> PendingCheckpoint {
    pending_descriptors_forced(host, None)
}

/// Active granular write-ahead descriptors. `forced` is the descriptor being
/// fsynced before its dispatch has mutated live state; it is included in the
/// snapshot and suppresses the matching coarse descriptor just like live
/// granular work does at normal step boundaries.
fn pending_descriptors_forced(host: &Host, forced: Option<&PendingItem>) -> PendingCheckpoint {
    let mut pending = PendingCheckpoint::default();
    let macro_live_ids = host.checkpoint_macro_active_journal_ids();
    let mut active: Vec<PendingItem> = Vec::new();
    for item in &host.checkpoint_dispatches {
        let live = match item.kind.as_str() {
            "model_request" => item.round.is_some_and(|id| host.llm_rounds.iter().any(|r| r.id.get() == id)),
            "program_request" => item.round.is_some_and(|id| host.rounds.iter().any(|r| r.id.get() == id && !r.ended())),
            "macro_model_step" | "macro_invocation" => macro_live_ids.contains(&item.id),
            _ => true,
        };
        if live && !active.iter().any(|old| old.id == item.id && old.kind == item.kind) {
            active.push(item.clone());
        }
    }
    if let Some(item) = forced {
        if !active.iter().any(|old| old.id == item.id && old.kind == item.kind) { active.push(item.clone()); }
    }
    let mut covered_models = std::collections::HashSet::new();
    let mut covered_programs = std::collections::HashSet::new();
    let mut covered_macro_epochs = std::collections::HashSet::new();
    for item in &active {
        match item.kind.as_str() {
            "model_request" => {
                if let Some(round) = item.round {
                    covered_models.insert(round);
                }
            }
            "program_request" => {
                if let Some(round) = item.round {
                    covered_programs.insert(round);
                }
            }
            "macro_model_step" => {
                if let Some(round) = item.round {
                    covered_models.insert(round);
                }
                if let Some(epoch) = item.epoch {
                    covered_macro_epochs.insert(epoch);
                }
            }
            "macro_invocation" => {
                if let Some(epoch) = item.epoch {
                    covered_macro_epochs.insert(epoch);
                }
            }
            _ => {}
        }
    }
    for round in host.rounds.iter() {
        let id = round.id.get();
        if round.kind == RoundKind::Model && covered_models.contains(&id) { continue; }
        if round.kind == RoundKind::Program || round.kind == RoundKind::Kernel {
            if covered_programs.contains(&id) { continue; }
        }
        let item = PendingItem {
            kind: match round.kind { RoundKind::Model => "model_round", RoundKind::Program => "program_round", RoundKind::Kernel => "kernel_program_round", RoundKind::Macro => "macro_round" }.to_owned(),
            id: format!("round:{id}"),
            round: Some(id),
            trigger: Some(hc(round.source)),
            round_root: Some(round.root_round.get()),
            macro_id: None,
            macro_version: None,
            epoch: Some(id),
        };
        match round.kind {
            RoundKind::Model => pending.model_rounds.push(item),
            RoundKind::Program | RoundKind::Kernel => pending.program_invocations.push(item),
            // Direct macro rounds are described by their macro invocation below;
            // not listing the carrier round separately avoids double reporting.
            RoundKind::Macro => {},
        }
    }
    for item in host.checkpoint_macro_generic_items() {
        if item.epoch.is_some_and(|epoch| covered_macro_epochs.contains(&epoch)) { continue; }
        pending.macro_invocations.push(item);
    }
    for (index, (owner, local, parent)) in host.bridge.pending_rounds().enumerate() {
        // Prefer the device owner. Only enrich ownerless local effects from
        // their live Program binding or the macro's recorded caller.
        let live = match owner {
            Some(id) => host.rounds.get(id),
            None => local.and_then(|id| host.rounds.get(id))
                .filter(|r| r.kind == RoundKind::Program)
                .or_else(|| parent.and_then(|id| host.rounds.iter().find(|r| r.id.get() == id))),
        };
        pending.device_effects.push(PendingItem {
            kind: "device_effect".to_owned(),
            id: format!("pending:{index}"),
            round: owner.map(RoundId::get).or_else(|| live.map(|r| r.id.get())),
            trigger: live.map(|r| hc(r.source)),
            round_root: live.map(|r| r.root_round.get()),
            epoch: live.map(|r| r.id.get()),
            ..Default::default()
        });
    }
    pending.device_records = host.bridge.records().collect();
    pending.dispatches = active;
    pending
}

fn archive_ref(host: &Host) -> Result<ArchiveRef, String> {
    let path = host.config.archive.path.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
    let present = path.as_deref().is_some_and(|p| Path::new(p).exists());
    #[cfg(feature = "sqlite")]
    let (mut head_count, mut heads) = (0u64, Vec::new());
    #[cfg(not(feature = "sqlite"))]
    let (head_count, heads) = (0u64, Vec::new());
    #[cfg(feature = "sqlite")]
    let mut item_labels = None;
    #[cfg(feature = "sqlite")]
    {
        if host.archive.is_wired() {
            for (index, slot) in host.harness.kernel().slots.iter().enumerate() {
                if slot.config.is_none() { continue; }
                let h = Handle { kernel: host.harness.kernel().id, slot: index, generation: slot.generation };
                if let Some(node) = host.archive.head(Some(h)) { head_count += 1; heads.push(crate::checkpoint::ArchiveHeadCheckpoint { handle: hc(h), node }); }
            }
        }
    }
    #[cfg(feature = "sqlite")]
    let visible_version = host.archive.durable_node_max()
        .map_err(|e| format!("checkpoint archive evidence cannot be read: {e:?}"))?;
    #[cfg(feature = "sqlite")]
    if host.archive.is_wired() {
        // PHASE49: durable archive rows stay in SQLite; the checkpoint stores
        // only a digest/epoch so an older/corrupt archive lacking the additive
        // item-label metadata cannot silently roll back item privacy state.
        item_labels = Some(host.archive.item_label_evidence().map_err(|e| format!("checkpoint archive item-label evidence: {e:?}"))?);
    }
    #[cfg(not(feature = "sqlite"))]
    let (visible_version, item_labels) = (0i64, None);
    Ok(ArchiveRef { path, present, visible_version, head_count, heads, item_labels })
}

#[cfg(feature = "sqlite")]
fn needs_archive_node(point: &crate::prompt::CachePoint) -> bool {
    point.parent().is_some() || point.origin.is_some() || point.inherited_provenance().is_some()
}

/// Build a complete checkpoint payload from live Host state. Definitions live in
/// Kernel/Harness/Macro registry; only their controlled exports are read.
pub fn build_payload(host: &Host, saved_at_us: u64, revision: u64) -> Result<CheckpointPayload, String> {
    #[cfg(feature = "sqlite")]
    let kernel = crate::checkpoint::export_kernel_with_prefix(host.harness.kernel(), |point| {
        let node = host.archive.node_of(point);
        // Host-supplied definition roots may be inline. A conversation
        // branch must never fall back to its old anchor or copied messages.
        if node.is_none() && needs_archive_node(point) {
            return Err(crate::checkpoint::CheckpointError::Corrupt(
                "committed recipe prefix has no node in this archive".into(),
            ));
        }
        Ok(node)
    }).map_err(|e| e.to_string())?;
    #[cfg(not(feature = "sqlite"))]
    let kernel = crate::checkpoint::export_kernel(host.harness.kernel()).map_err(|e| e.to_string())?;
    assemble_payload(host, kernel, saved_at_us, revision, None)
}

fn payload_for_save(host: &mut Host, saved_at_us: u64, revision: u64, forced: Option<&PendingItem>) -> Result<CheckpointPayload, String> {
    #[cfg(feature = "sqlite")]
    let kernel = crate::checkpoint::export_kernel_with_prefix(host.harness.kernel(), |point| {
        let node = host.archive.node_of(point);
        // Direct Kernel commits and freshly trimmed anchors may have no
        // writer ticket. Save their exact immutable point once, before the
        // checkpoint reads the archive watermark. Do not select a new head.
        if node.is_none() && needs_archive_node(point) {
            return host.archive.save_prefix(point).map(Some).map_err(|error| {
                crate::checkpoint::CheckpointError::Corrupt(format!("cannot persist recipe prefix: {error}"))
            });
        }
        Ok(node)
    }).map_err(|e| e.to_string())?;
    #[cfg(not(feature = "sqlite"))]
    let kernel = crate::checkpoint::export_kernel(host.harness.kernel()).map_err(|e| e.to_string())?;
    // A child may have been activated, or its trimmed root first archived,
    // between steps. Finish the same one-time binding as Host::step before
    // publishing the snapshot. Recovery must never need to create a grant.
    #[cfg(feature = "sqlite")]
    for (handle, node) in host.new_dynamic_prefixes() {
        host.bind_dynamic_prefix(handle, node)
            .map_err(|e| format!("cannot bind dynamic recipe prefix {node}: {e}"))?;
    }
    assemble_payload(host, kernel, saved_at_us, revision, forced)
}

fn assemble_payload(
    host: &Host, kernel: crate::checkpoint::KernelCheckpoint, saved_at_us: u64, revision: u64,
    forced: Option<&PendingItem>,
) -> Result<CheckpointPayload, String> {
    #[cfg(feature = "sqlite")]
    let mut kernel = kernel;
    #[cfg(feature = "sqlite")]
    if !host.rewind.is_empty() {
        for slot in &mut kernel.slots {
            let Some(recipe) = &mut slot.recipe else { continue; };
            let h = Handle { kernel: kernel.kernel_id, slot: slot.slot, generation: slot.generation };
            // Match rewind_next: a retarget or a successful edit can move
            // the recipe without advancing the old cycle.
            if let Some(cycle) = host.rewind.get(&h)
                && cycle.depth != 0
                && let Some(live) = host.kernel().lookup(h).and_then(|s| s.recipe.as_ref())
                && std::sync::Arc::ptr_eq(&live.point, &cycle.cursor)
            {
                recipe.rewind_depth = Some(cycle.depth);
            }
        }
    }
    let harness = host.harness.checkpoint_export()?;
    let permissions = host.harness.checkpoint_permissions();
    let registry = host.macro_runner.registry().checkpoint_export(saved_at_us)?;
    let grants = host.macro_runner.grants().checkpoint_export();
    let mut macro_bindings = Vec::with_capacity(host.macro_bindings.len());
    for (h, list) in &host.macro_bindings {
        macro_bindings.push(crate::checkpoint::HostMacroBindingCheckpoint { handle: hc(*h), bindings: list.iter().map(|b| MacroBindingCheckpoint { code: b.code, id: b.id.clone(), version: b.version, label: b.label.clone() }).collect() });
    }
    let mut caller_scopes = Vec::with_capacity(host.caller_scopes.len());
    for (h, scope) in &host.caller_scopes {
        caller_scopes.push(crate::checkpoint::HostCallerScopeCheckpoint { handle: hc(*h), scope: serde_json::to_value(scope).map_err(|e| e.to_string())? });
    }
    #[cfg(feature = "sqlite")]
    let (mut archive_acl, mut archive_owned, mut archive_grants) = (
        Vec::with_capacity(host.archive_acl.len()),
        Vec::with_capacity(host.archive_owned.len()),
        Vec::with_capacity(host.archive_grants.len()),
    );
    #[cfg(not(feature = "sqlite"))]
    let (archive_acl, archive_owned, archive_grants) = (Vec::new(), Vec::new(), Vec::new());
    #[cfg(feature = "sqlite")]
    for entry in &host.archive_acl {
        let (kind, source_read) = match entry.source {
            super::ArchiveAclSource::OwnBranch { .. } => ("own_branch", None),
            super::ArchiveAclSource::Read(id) => ("read", Some(id.get())),
            super::ArchiveAclSource::PendingRevoke => ("pending_revoke", None),
        };
        archive_acl.push(crate::checkpoint::ArchiveAclCheckpoint { kind: kind.to_owned(), holder: entry.holder.clone(), target: entry.target.map(hc), verb: entry.verb.name().to_owned(), grant_id: entry.grant_id, source_read, branch: entry.branch, fingerprint: entry.fingerprint.clone() });
    }
    #[cfg(feature = "sqlite")]
    for h in &host.archive_owned { archive_owned.push(hc(*h)); }
    #[cfg(feature = "sqlite")]
    for (h, branch) in &host.archive_grants { archive_grants.push(crate::checkpoint::HostArchiveGrantCheckpoint { handle: hc(*h), branch: *branch }); }
    #[cfg(feature = "sqlite")]
    let archive_identities = Some(host.archive.checkpoint_identities());
    #[cfg(not(feature = "sqlite"))]
    let archive_identities = None;
    let mut builtin_tools = BTreeMap::new();
    if host.config.tools.enabled && host.config.concurrency.slots >= 3 {
        for (name, program, slot) in super::builtin_tool_slots(&host.config) {
            if let Some(h) = host.tool_handle(name)
                && h.slot == slot
                && host.kernel().lookup(h).is_some_and(|s| builtin_matches(s, program))
            {
                builtin_tools.insert(name.to_owned(), hc(h));
            }
        }
    }
    let any_fences = host.tools.export_any_fences(saved_at_us)?;
    let host_cp = HostCheckpoint { now: saved_at_us, builtin_tools, macro_bindings, caller_scopes, archive_acl, archive_owned, archive_grants, archive_identities, any_fences };
    #[cfg(feature = "sqlite")]
    validate_p05_credentials(&harness, &host_cp)?;
    Ok(CheckpointPayload {
        schema_version: SCHEMA_VERSION, revision, saved_at_us,
        archive: archive_ref(host)?,
        kernel, harness, permissions,
        macros: crate::checkpoint::MacrosCheckpoint { registry, grants, next_invocation: host.macro_runner.next_invocation() },
        host: host_cp,
        pending: pending_descriptors_forced(host, forced),
    })
}

/// Stable dirty-state digest, excluding the revision and save timestamp.
pub fn state_signature(payload: &CheckpointPayload) -> Result<String, String> {
    signature_for_save(payload.clone()).map(|(_, signature)| signature)
}

/// Normalize only the owned snapshot, never the live Host. Return the same
/// allocation with its envelope fields restored for the actual durable save.
fn signature_for_save(mut payload: CheckpointPayload) -> Result<(CheckpointPayload, String), String> {
    let revision = std::mem::take(&mut payload.revision);
    let saved_at = std::mem::take(&mut payload.saved_at_us);
    let signature = crate::checkpoint::payload_checksum(&payload).map_err(|e| e.to_string())?;
    payload.revision = revision;
    payload.saved_at_us = saved_at;
    Ok((payload, signature))
}

fn validate_prefix_nodes(cp: &CheckpointPayload) -> Result<(), String> {
    for recipe in cp.kernel.slots.iter().filter_map(|slot| slot.recipe.as_ref()) {
        // A cycle completes within 100 commits. The active limit may
        // have been hot-edited since the preceding commit.
        if let Some(depth) = recipe.rewind_depth {
            if !(1..100).contains(&depth) {
                return Err(format!("invalid checkpoint rewind depth {depth}"));
            }
            if !recipe.prefix_node.or(recipe.anchor_node).is_some_and(|id| id > 0 && id <= cp.archive.visible_version)
                || recipe.fresh_items.is_some() || recipe.fresh_core.is_some()
            {
                return Err("checkpoint rewind depth requires an archived prefix".into());
            }
        }
        let Some(node) = recipe.prefix_node else { continue; };
        if node <= 0 || node > cp.archive.visible_version {
            return Err(format!("checkpoint prefix node {node} is outside the saved archive"));
        }
        if recipe.fresh_items.is_some() || recipe.fresh_core.is_some() {
            return Err(format!("checkpoint prefix node {node} conflicts with an inline prefix"));
        }
    }
    Ok(())
}

fn check_archive(host: &Host, saved: &ArchiveRef) -> Result<i64, String> {
    let current = host.config.archive.path.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match (saved.path.as_deref(), current) {
        (Some(old), Some(now)) if normalized_path(old) == normalized_path(now) => {}
        (None, None) => {}
        (old, now) => return Err(format!("checkpoint archive mismatch: checkpoint expected {:?}, configuration opens {:?}", old, now)),
    }
    if saved.present && saved.path.as_deref().is_some_and(|p| !Path::new(p).exists()) {
        return Err("checkpoint archive mismatch: the archive file recorded by the checkpoint is missing".to_owned());
    }
    #[cfg(feature = "sqlite")]
    let visible = if host.archive.is_wired() { host.archive.durable_node_max().map_err(|e| format!("checkpoint archive mismatch: archive evidence cannot be read: {e:?}"))? } else { 0 };
    #[cfg(not(feature = "sqlite"))]
    let visible = 0;
    #[cfg(feature = "sqlite")]
    for expected in &saved.heads {
        // Verify the saved committed node is still materializable from the
        // durable archive (not merely that a count matches). Archive node ids
        // are monotonic; recovery never deletes nodes. The in-memory head map
        // is restored after recipes are bound (see restore_on_start).
        host.archive.prefix(expected.node).map_err(|e| format!("checkpoint archive mismatch: Trigger slot {} generation {} saved head node {} is unavailable: {e}", expected.handle.slot, expected.handle.generation, expected.node))?;
    }
    #[cfg(feature = "sqlite")]
    if let Some(saved_labels) = &saved.item_labels {
        if !host.archive.is_wired() {
            return Err("checkpoint archive mismatch: checkpoint has item-label evidence but no archive is wired".to_owned());
        }
        let current = host.archive.item_label_evidence().map_err(|e| format!("checkpoint archive mismatch: item-label evidence cannot be read: {e:?}"))?;
        if saved_labels.revision > current.revision {
            return Err(format!("checkpoint archive mismatch: archive item-label revision {} is older than checkpoint evidence {}", current.revision, saved_labels.revision));
        }
        if saved_labels.revision == current.revision && current != *saved_labels {
            return Err(format!("checkpoint archive mismatch: archive item-label state at revision {} differs from checkpoint evidence", current.revision));
        }
        // A strictly newer revision means host label/edit operations persisted
        // in the durable archive after the last checkpoint; archive is authoritative.
    }
    #[cfg(not(feature = "sqlite"))]
    let _ = &saved.item_labels;
    check_archive_watermark(visible, saved)
}

// Keep the more specific head and item-label diagnostics when a rollback
// invalidates both that evidence and the overall archive watermark.
fn check_archive_watermark(visible: i64, saved: &ArchiveRef) -> Result<i64, String> {
    if visible < saved.visible_version {
        return Err(format!("checkpoint archive mismatch: archive durable node max {visible} is older than checkpoint evidence {}", saved.visible_version));
    }
    Ok(visible)
}

/// Validate the P05 credential snapshot as one consistent pair. A legacy
/// snapshot has neither side's new fields and migrates fail-closed to zero
/// clearance/no classes. A new snapshot must carry both sides and every
/// handle's clearance and content classes must agree between Harness and
/// ArchiveHost before either side is applied.
fn validate_p05_credentials(
    harness: &crate::checkpoint::HarnessCheckpoint,
    host: &crate::checkpoint::HostCheckpoint,
) -> Result<(), String> {
    let legacy_harness = harness.classes.is_none();
    let legacy_archive = host.archive_identities.is_none();
    if legacy_harness != legacy_archive {
        return Err("P05 credential snapshot is incomplete (one side legacy, one new); refusing partial restore".to_owned());
    }
    let Some(classes) = &harness.classes else { return Ok(()); };
    let identities = host.archive_identities.as_ref().expect("both sides presence checked");
    use std::collections::BTreeMap;
    let mut archive: BTreeMap<String, (u8, crate::content_class::ContentClass)> = BTreeMap::new();
    for entry in identities {
        let id = crate::harness::id(handle(&entry.handle));
        if archive.insert(id.clone(), (entry.clearance, entry.content_classes)).is_some() {
            return Err(format!("duplicate archive identity handle {id}"));
        }
        let harness_clearance = harness.clearance.get(&id).copied().unwrap_or(0);
        if harness_clearance != entry.clearance {
            return Err(format!("P05 clearance mismatch for {id}: Harness {harness_clearance}, Archive {}", entry.clearance));
        }
        let harness_classes = classes.get(&id).copied().unwrap_or_default();
        if harness_classes != entry.content_classes {
            return Err(format!("P05 content_classes mismatch for {id}: Harness {:?}, Archive {:?}", harness_classes.bits(), entry.content_classes.bits()));
        }
    }
    for (id, clearance) in &harness.clearance {
        match archive.get(id) {
            Some((archive_clearance, _)) if archive_clearance == clearance => {}
            Some((archive_clearance, _)) => return Err(format!("P05 clearance mismatch for {id}: Harness {clearance}, Archive {archive_clearance}")),
            None if *clearance == 0 => {}
            None => return Err(format!("P05 clearance for {id} has no Archive identity")),
        }
    }
    for (id, content) in classes {
        match archive.get(id) {
            Some((_, archive_classes)) if archive_classes == content => {}
            Some((_, archive_classes)) => return Err(format!("P05 content_classes mismatch for {id}: Harness {:?}, Archive {:?}", content.bits(), archive_classes.bits())),
            None if *content == crate::content_class::ContentClass::NONE => {}
            None => return Err(format!("P05 content_classes for {id} has no Archive identity")),
        }
    }
    Ok(())
}

/// Pre-r8 active ACL ledger entries have fingerprint None. A branch-bearing
/// one can be safely migrated during reconcile only by matching an exact live
/// whole-branch host row; without a saved branch root (pre-r7) there is no
/// safe identity check, so startup is refused before any state is mutated.
fn validate_archive_acl_migration(entries: &[crate::checkpoint::ArchiveAclCheckpoint]) -> Result<(), String> {
    for entry in entries {
        if entry.kind == "pending_revoke" { continue; }
        if entry.kind == "own_branch" || entry.kind == "read" {
            if entry.fingerprint.is_none() {
                if entry.branch.is_none() {
                    return Err(format!("legacy pre-r8 archive ACL entry for holder `{}` has no fingerprint and no branch root; refusing unsafe migration — restore a fresh snapshot or explicitly migrate/revoke this ACL entry", entry.holder));
                }
                if entry.target.is_none() {
                    return Err(format!("legacy pre-r8 archive ACL entry for holder `{}` has no target handle; refusing unsafe migration", entry.holder));
                }
            }
        }
    }
    Ok(())
}


/// Fingerprint Some entries that fail exact live-row equality are untrusted:
/// their Harness source will be withdrawn and their saved id must be classified
/// before mutation. The only unrestricted Branch fields=NULL row we may adopt
/// for cleanup is the exact saved grant id satisfying the complete host whole-row
/// predicate. Restricted/foreign/absent successors are left untouched. Any
/// other unrestricted whole-branch row would leave unremovable width, so refuse
/// startup before state changes instead of restoring it.
#[cfg(feature = "sqlite")]
fn validate_archive_acl_mismatches(host: &Host, entries: &[crate::checkpoint::ArchiveAclCheckpoint]) -> Result<(), String> {
    use crate::history::{Scope, Verb};
    for a in entries {
        if a.kind == "pending_revoke" { continue; }
        if a.kind != "own_branch" && a.kind != "read" { continue; }
        let verb = match a.verb.as_str() { "read" => Verb::Read, "edit" => Verb::Edit, other => return Err(format!("unknown archive ACL verb {other}")), };
        if a.kind == "read" && verb != Verb::Read {
            return Err(format!("archive ACL read entry for holder `{}` has unexpected verb `{}`; refusing unsafe restore", a.holder, a.verb));
        }
        if host.archive_acl_live_row_checkpoint(a, verb).is_some() { continue; }
        let unrestricted_branch = |g: &crate::history::Grant| g.scope == Scope::Branch && g.fields.is_none();
        let saved_row = host.archive.live_grant(&a.holder, a.grant_id, verb);
        if let Some(row) = &saved_row {
            if unrestricted_branch(row) {
                if a.branch == Some(row.node) && row.issuer == "host" && row.derived_from.is_none() { continue; }
                return Err(format!("archive ACL checkpoint entry for holder `{}` verb `{}` has a mismatched fingerprint or branch for grant id {}, which names an ambiguous unrestricted whole-branch row; refusing unsafe restore", a.holder, a.verb, a.grant_id));
            }
        }
        if a.kind == "read" {
            let other_whole = if let Some(branch) = a.branch {
                host.archive.live_grants_of(&a.holder, verb).into_iter().any(|g| g.id != a.grant_id && g.scope == Scope::Branch && g.fields.is_none() && g.node == branch)
            } else {
                host.archive.live_grants_of(&a.holder, verb).into_iter().any(|g| g.scope == Scope::Branch && g.fields.is_none())
            };
            if other_whole {
                return Err(format!("archive ACL read entry for holder `{}` verb `{}` has a mismatched fingerprint/branch while another unrestricted whole-branch row exists for the saved branch; refusing unsafe restore", a.holder, a.verb));
            }
        }
        if let Some(row) = host.archive.live_grant_by_id(a.grant_id) {
            if unrestricted_branch(&row) {
                return Err(format!("archive ACL checkpoint grant id {} is now an unrestricted whole-branch row with a different holder/verb; refusing unsafe restore", a.grant_id));
            }
        }
    }
    Ok(())
}
/// Fail-closed restore into a freshly built Host. The caller returns Err on any
/// error, leaving the previous checkpoint file untouched (never silently reset).
pub fn restore_on_start(host: &mut Host, envelope: crate::checkpoint::CheckpointEnvelope) -> Result<RecoveryReport, String> {
    let cp = envelope.payload;
    if cp.schema_version != SCHEMA_VERSION { return Err(format!("unsupported checkpoint schema version {}", cp.schema_version)); }
    validate_prefix_nodes(&cp)?;
    let visible = check_archive(host, &cp.archive)?;
    if cp.saved_at_us > 0 && host.config.recovery.on_restart != super::config::RecoveryRestartMode::Pause {
        return Err("recovery.on_restart is not pause; schema v1 only implements safe pause".to_owned());
    }
    // Stage all validated DTOs before mutating anything that matters. Each
    // primitive validates first and only then replaces its state. P05 identity
    // tables are restored into both sides before any archive_owned/lineage/
    // stale-read check can consult archive.reaches or may_read.
    validate_archive_acl_migration(&cp.host.archive_acl)?;
    #[cfg(feature = "sqlite")]
    validate_archive_acl_mismatches(host, &cp.host.archive_acl)?;
    validate_p05_credentials(&cp.harness, &cp.host)?;
    if let Some(fences) = &cp.host.any_fences {
        fences
            .validate()
            .map_err(|e| format!("invalid AnyMatching checkpoint fence snapshot: {e}"))?;
    }
    // Restore recovered Any fences before any Trigger can run. Counts are
    // checked against the live ledger limits inside the dynamic set; an
    // over-limit or invalid snapshot fails the whole restore instead of
    // dropping guards. This creates the one host set only when fences exist.
    let any_max_age_us = host.candidate_max_age_us();
    host.tools
        .restore_any_fences(cp.host.any_fences.as_ref(), any_max_age_us)?;
    let (handles, bindings) = restore_with_tools(&host.config, host.harness.kernel_mut(), &cp)?;
    host.tools.handles = bindings;
    host.harness.checkpoint_restore(&cp.harness, &cp.permissions)?;
    #[cfg(feature = "sqlite")]
    host.archive.restore_identity_checkpoint(cp.host.archive_identities.as_deref())?;
    host.macro_runner.registry_mut().restore_checkpoint(&cp.macros.registry)?;
    host.macro_runner.grants_mut().restore_checkpoint(&cp.macros.grants)?;
    host.macro_runner.restore_next_invocation(cp.macros.next_invocation);
    // Rebuild recipes from archive node prefixes (or a fresh definition root).
    #[cfg(feature = "sqlite")]
    for sc in &cp.kernel.slots {
        let Some(recipe) = &sc.recipe else { continue; };
        let h = Handle { kernel: cp.kernel.kernel_id, slot: sc.slot, generation: sc.generation };
        let point = if let Some(node) = recipe.prefix_node.or(recipe.anchor_node) {
            host.archive.prefix(node).map_err(|e| format!("checkpoint archive cannot provide prefix node {node}: {e}"))?
        } else {
            crate::prompt::checkpoint_fresh_point(recipe)?
        };
        if let Some(depth) = recipe.rewind_depth {
            // Walk only structural parents, never edit audit links. Keep
            // the same Arcs as the restored recipe for rewind_next.
            let anchor = std::iter::successors(Some(&point), |p| p.parent())
                .nth(depth as usize)
                .ok_or_else(|| format!("checkpoint rewind depth {depth} exceeds the prefix chain"))?;
            host.rewind.insert(h, super::RewindCursor {
                anchor: anchor.clone(), cursor: point.clone(), depth,
            });
        }
        host.harness.kernel_mut().restore_recipe_checkpoint(h, point, recipe)?;
    }
    #[cfg(not(feature = "sqlite"))]
    if cp.kernel.slots.iter().any(|s| s.recipe.is_some()) {
        return Err("checkpoint contains prompt recipes but this build has no archive support".to_owned());
    }
    // Reattach each verified checkpoint head to the live Handle map so restored
    // recipes and commits continue from the committed archive node.
    #[cfg(feature = "sqlite")]
    for expected in &cp.archive.heads {
        let h = handle(&expected.handle);
        if host.harness.kernel().slots.get(h.slot()).is_some_and(|slot| slot.generation == h.generation) {
            host.archive.set_head(Some(h), expected.node).map_err(|e| format!("checkpoint archive head cannot be restored: {e}"))?;
        }
    }
    // Archive ACL reconciliation: restore the host-side ledger that records
    // which DB grant rows each authority created, then let the existing W6.6
    // reconcile revoke every row whose permission source is no longer live in
    // the restored permission graph. Only own-branch grants the archive still
    // authorizes are marked owned, so an old snapshot cannot re-grant a branch
    // revoked in the archive DB (W6.6). Durable pending-revocation intents
    // loaded by try_new are preserved after the snapshot entries.
    #[cfg(feature = "sqlite")]
    {
        let pending_existing = std::mem::take(&mut host.archive_acl);
        let mut acl = Vec::with_capacity(cp.host.archive_acl.len() + pending_existing.len());
        for a in &cp.host.archive_acl {
            let verb = match a.verb.as_str() { "read" => crate::history::Verb::Read, "edit" => crate::history::Verb::Edit, other => return Err(format!("unknown archive ACL verb {other}")), };
            let target = a.target.as_ref().map(handle);
            let source = match a.kind.as_str() {
                "own_branch" => super::ArchiveAclSource::OwnBranch { holder: target.ok_or_else(|| "own_branch archive ACL entry lacks target".to_owned())? },
                "read" => super::ArchiveAclSource::Read(crate::contract::GrantId::from_raw(a.source_read.ok_or_else(|| "read archive ACL entry lacks source id".to_owned())?).ok_or_else(|| "archive ACL source grant id 0".to_owned())?),
                "pending_revoke" => super::ArchiveAclSource::PendingRevoke,
                other => return Err(format!("unknown archive ACL source kind {other}")),
            };
            acl.push(super::ArchiveAclEntry { source, holder: a.holder.clone(), target, verb, grant_id: a.grant_id, branch: a.branch, fingerprint: a.fingerprint.clone() });
        }
        acl.extend(pending_existing);
        host.archive_acl = acl;
        host.archive_owned.clear();
        host.archive_grants.clear();
        for saved in &cp.host.archive_grants {
            let h = handle(&saved.handle);
            if host.harness.kernel().slots.get(h.slot()).is_some_and(|slot| slot.generation == h.generation && slot.config.is_some()) {
                host.archive_grants.insert(h, saved.branch);
            }
        }
        // First carry still-live own/delegated branch grants from the saved
        // branch onto any branch-rooted successor (recovery commits can open a
        // fresh branch). Only then is stale_reads allowed to judge current-head
        // reachability; a revoked/expired/old-generation source never extends.
        host.extend_archive_acl_lineage();
        for saved in &cp.host.archive_owned {
            let h = handle(saved);
            let Some(slot) = host.harness.kernel().slots.get(h.slot()).filter(|slot| slot.generation == h.generation && slot.config.is_some()) else { continue; };
            let Some(node) = host.archive.head(Some(h)).or_else(|| slot.recipe.as_ref().and_then(|r| host.archive.node_of(&r.point))) else { continue; };
            let still_allowed = host.archive.full_read(h, slot.ring, node)
                && host.archive.reaches(h, slot.ring, node, crate::history::Verb::Edit).unwrap_or(false);
            if still_allowed {
                host.archive_owned.insert(h);
                let branch = host.archive.branch_root(node).unwrap_or_else(|_| cp.host.archive_grants.iter().find(|entry| entry.handle == *saved).map_or(0, |entry| entry.branch));
                host.archive_grants.insert(h, branch);
            }
        }
        // Treat every restored prefix as already bootstrapped, including
        // legacy snapshots and snapshots made before a later revocation.
        // Never reconstruct access from a recipe or an earlier grant list.
        host.archive_prefix_reads.clear();
        for (handle, node) in host.new_dynamic_prefixes() {
            let chain = host.archive.chain(node)
                .map_err(|e| format!("checkpoint archive cannot resolve prefix {node}: {e}"))?;
            host.archive_prefix_reads.extend(chain.into_iter().map(|id| (handle, id)));
        }
        // Archive-backing check for restored root/delegated Read sources: if the
        // archive DB no longer authorizes the target node (for example W6.6
        // revoked the branch grant after this snapshot was written), withdraw
        // the corresponding Harness Read source. The subsequent reconcile then
        // revokes the stale archive ACL row too; an old snapshot neither grants
        // nor advertises read authority the archive has withdrawn.
        let mut stale_reads: Vec<(Handle, Handle)> = Vec::new();
        for a in &cp.host.archive_acl {
            if a.kind != "read" || a.verb != "read" { continue; }
            let (Some(target), Some(source_id)) = (a.target.as_ref().map(handle), a.source_read) else { continue; };
            let Ok(reader) = host.harness.resolve(&a.holder) else { continue; };
            let Some(source) = crate::contract::GrantId::from_raw(source_id) else { continue; };
            if !host.harness.archive_read_live(source) { continue; }
            // Every entry must prove the exact live SQL row by full fingerprint
            // and branch (fingerprint None legacy and Some mismatch/tamper alike).
            // Never keep a Harness source merely because some whole_read is
            // reachable today; mismatches are withdrawn before reconciliation.
            if host.archive_acl_live_row_checkpoint(a, crate::history::Verb::Read).is_none() { stale_reads.push((reader, target)); continue; }
            let target_in_service = host.harness.resolve(&crate::harness::id(target)).ok() == Some(target);
            let allowed = target_in_service && host.target_archive_node(target).is_some_and(|node| {
                let ring = host.harness.kernel().slots.get(reader.slot()).map(|s| s.ring).unwrap_or(crate::Ring::Reactor);
                host.archive.full_read(reader, ring, node)
            });
            if !allowed { stale_reads.push((reader, target)); }
        }
        for (reader, target) in stale_reads { host.harness.withdraw(reader, target, "read"); }
        host.sync_archive_acl();
    }
    host.macro_bindings.clear();
    for entry in &cp.host.macro_bindings {
        let h = handle(&entry.handle);
        host.macro_bindings.insert(h, entry.bindings.iter().map(|b| super::macro_host::MacroBinding { code: b.code, id: b.id.clone(), version: b.version, label: b.label.clone() }).collect());
    }
    host.caller_scopes.clear();
    for entry in &cp.host.caller_scopes {
        let scope: crate::macros::DataScope = serde_json::from_value(entry.scope.clone()).map_err(|e| format!("invalid checkpoint data scope: {e}"))?;
        host.caller_scopes.insert(handle(&entry.handle), scope);
    }
    let restored_signature = state_signature(&cp)?;
    host.now = cp.saved_at_us;
    let kernel = host.harness.kernel();
    let mut paused = Vec::new();
    for h in &handles {
        if let Some(state) = kernel.state(handle(h)) && state.status() == crate::contract::Status::Paused { paused.push(h.clone()); }
    }
    let report = report_for_checkpoint(&cp, handles.clone(), paused, visible);
    host.bridge.recover_receipts(cp.pending.device_records)?;
    host.recovery = Some(report.clone());
    host.checkpoint_last_state = Some(restored_signature);
    Ok(report)
}

impl Host {
    /// Audit-only recent device results followed by currently outstanding tickets.
    /// Disabled without durable checkpoints. No returned ID can operate a device.
    pub fn device_receipts(&self) -> impl Iterator<Item = crate::checkpoint::DeviceRecord> + '_ {
        self.bridge.records()
    }

    /// Last RecoveryReport produced by this Host's startup (None for a fresh host).
    pub fn recovery_report(&self) -> Option<&RecoveryReport> { self.recovery.as_ref() }
    /// Whether the durable checkpoint mode is enabled for this Host.
    pub fn checkpoint_enabled(&self) -> bool { self.checkpoint.is_some() }
    /// Last committed checkpoint revision (0 when none has been written).
    pub fn checkpoint_revision(&self) -> u64 { self.checkpoint.as_ref().map_or(0, |s| s.revision()) }
    /// Whether a checkpoint failure has fail-stopped this Host.
    pub fn checkpoint_failed(&self) -> bool { self.checkpoint_failed }
    /// Explicit durability boundary: atomically write the current dynamic state
    /// as the next checkpoint revision. Off mode does no I/O and reports an error.
    pub fn checkpoint_now(&mut self) -> Result<u64, String> {
        if self.checkpoint.is_none() { return Err("checkpoint.mode is off".to_owned()); }
        if self.checkpoint_failed { return Err("checkpoint has already failed; host is fail-stopped".to_owned()); }
        let now = self.now;
        match self.commit_checkpoint(now, true) {
            Ok(revision) => Ok(revision),
            Err(error) => { self.fail_checkpoint(now, &error); Err(error) }
        }
    }
    /// Write-ahead barrier before a durable step may dispatch any external work.
    /// It records the previous committed state plus one uncertain `step_write_ahead`
    /// descriptor. If the process is hard-killed inside `step_inner`, the next
    /// recovery reports that descriptor once and never replays the step. After a
    /// successful step, `checkpoint_after_step` replaces it with the final state
    /// (or the same digest skips the write). Off mode does nothing.
    pub(crate) fn checkpoint_before_step(&mut self, now: u64) {
        if self.checkpoint.is_none() || self.checkpoint_failed { return; }
        self.checkpoint_step_seq = self.checkpoint_step_seq.saturating_add(1);
        let mark = PendingItem { kind: "step_write_ahead".to_owned(), id: format!("step#{}", self.checkpoint_step_seq), round: None, trigger: None, ..Default::default() };
        let Some(store) = self.checkpoint.as_ref() else { return; };
        let revision = store.revision().saturating_add(1);
        let result = (|| -> Result<(), String> {
            let mut payload = payload_for_save(self, now, revision, None)?;
            payload.pending.step_write_ahead = Some(mark);
            let store = self.checkpoint.as_mut().expect("checkpoint checked");
            store.save(payload).map_err(|e| e.to_string())?;
            // Only this barrier has step_write_ahead. A subsequent ordinary
            // snapshot must replace it even when all Trigger state is idle.
            // The store still seals and syncs the full barrier on every step.
            self.checkpoint_last_state = None;
            Ok(())
        })();
        if let Err(error) = result { self.fail_checkpoint(now, &error); }
    }

    /// Granular write-ahead: persist one descriptor immediately before the
    /// external dispatch it describes. Existing descriptors remain; a macro
    /// model step replaces that invocation's coarse macro_invocation record.
    /// Off mode does nothing. Returns false after a durable write failure (the
    /// caller must not dispatch); the Host is then fail-stopped.
    pub(crate) fn checkpoint_record_dispatch(&mut self, item: PendingItem, now: u64) -> bool {
        if self.checkpoint.is_none() { return true; }
        if self.checkpoint_failed { return false; }
        self.checkpoint_dispatches.retain(|old| {
            !(old.id == item.id && old.kind == item.kind)
                && !(item.kind == "macro_model_step" && old.kind == "macro_invocation" && old.epoch == item.epoch)
        });
        self.checkpoint_dispatches.push(item.clone());
        let Some(store) = self.checkpoint.as_ref() else { return true; };
        let revision = store.revision().saturating_add(1);
        let result = (|| -> Result<(), String> {
            let payload = payload_for_save(self, now, revision, Some(&item))?;
            let (payload, signature) = signature_for_save(payload)?;
            let store = self.checkpoint.as_mut().expect("checkpoint checked");
            store.save(payload).map_err(|e| e.to_string())?;
            self.checkpoint_last_state = Some(signature);
            Ok(())
        })();
        if let Err(error) = result { self.fail_checkpoint(now, &error); false } else { true }
    }

    /// Write ahead for this dispatch pass only. A round can queue another
    /// action after its previous receipt and checkpoint. Remembering just
    /// that the round was journaled once would miss that second send.
    pub(crate) fn checkpoint_device_preflight(&mut self, now: u64) -> bool {
        if self.checkpoint.is_none() { return true; }
        if self.checkpoint_failed { return false; }
        // Use the bridge's own attribution mapping, including local Program
        // streams and Kernel builtins. Historical ledger counts cannot tell
        // whether a particular stream is still waiting for dispatch.
        let mut requests: Vec<PendingItem> = Vec::new();
        let mut possible = Vec::new();
        for ticket in self.kernel().waiting_tickets() {
            let stream = ticket.stream();
            let round = self.rounds.effect_round(stream).and_then(|id| self.rounds.get(id))
                .or_else(|| {
                    let parent = self.bridge.macro_effect_parent(stream)?;
                    self.rounds.iter().find(|r| r.id.get() == parent)
                });
            let Some(round) = round else { continue; };
            possible.push(self.bridge.possible_record(ticket, round, now));
            if requests.iter().any(|item| item.round == Some(round.id.get())) { continue; }
            requests.push(PendingItem {
                kind: "device_request".to_owned(),
                id: format!("device:round:{}", round.id.get()),
                round: Some(round.id.get()),
                trigger: Some(hc(round.source)),
                round_root: Some(round.root_round.get()),
                macro_id: None,
                macro_version: None,
                epoch: Some(round.id.get()),
            });
        }
        if requests.is_empty() { return true; }
        let Some(store) = self.checkpoint.as_ref() else { return true; };
        let revision = store.revision().saturating_add(1);
        let result = (|| -> Result<(), String> {
            let mut payload = payload_for_save(self, now, revision, None)?;
            // Do not cache these in checkpoint_dispatches. After send, the
            // bridge owns pending tickets. Preserve any earlier tickets still
            // awaiting receipts even if this round has more work to send.
            payload.pending.dispatches.extend(requests);
            payload.pending.device_records.extend(possible);
            let (payload, signature) = signature_for_save(payload)?;
            if self.checkpoint_last_state.as_deref() == Some(signature.as_str()) {
                return Ok(());
            }
            let store = self.checkpoint.as_mut().expect("checkpoint checked");
            store.save(payload).map_err(|e| e.to_string())?;
            self.checkpoint_last_state = Some(signature);
            Ok(())
        })();
        if let Err(error) = result { self.fail_checkpoint(now, &error); false } else { true }
    }

    /// Drop granular descriptors for a settled round (all kinds, or one kind).
    pub(crate) fn checkpoint_clear_dispatches_round(&mut self, round: RoundId, kind: Option<&str>) {
        self.checkpoint_dispatches.retain(|item| {
            !(item.round == Some(round.get()) && kind.is_none_or(|k| item.kind == k))
        });
    }

    fn commit_checkpoint(&mut self, now: u64, explicit: bool) -> Result<u64, String> {
        let Some(store) = self.checkpoint.as_ref() else { return Err("checkpoint.mode is off".to_owned()); };
        let previous = store.revision();
        let revision = previous.saturating_add(1);
        let payload = payload_for_save(self, now, revision, None)?;
        let (payload, signature) = signature_for_save(payload)?;
        if !explicit && self.checkpoint_last_state.as_deref() == Some(signature.as_str()) { return Ok(previous); }
        let store = self.checkpoint.as_mut().expect("checkpoint checked above");
        let saved = store.save(payload).map_err(|e| e.to_string())?;
        self.checkpoint_last_state = Some(signature);
        Ok(saved)
    }
    fn fail_checkpoint(&mut self, now: u64, error: &str) {
        if self.checkpoint_failed { return; }
        self.checkpoint_failed = true;
        // Observable, redacted failure: no raw provider/body data enters the event.
        let reason: String = error.chars().take(240).collect();
        self.bus.emit(now, crate::obs::EventKind::Other("checkpoint.failed".to_owned()), None, None, json!({"reason": reason, "durable": false}));
        self.estop("checkpoint commit failed; durable state was not advanced");
    }
    /// Commit boundary after one successful Host::step pass. Dirty state is saved
    /// before the next external model/device action can start. Only a matching
    /// snapshot without a step marker can skip the write. A write failure emits
    /// checkpoint.failed and estops the Host, preserving the last good version.
    pub(crate) fn checkpoint_after_step(&mut self, now: u64) {
        if self.checkpoint.is_none() || self.checkpoint_failed { return; }
        // Compare and persist the same snapshot, including its archive head.
        if let Err(error) = self.commit_checkpoint(now, false) {
            self.fail_checkpoint(now, &error);
        }
    }
}

impl Host {
    /// Contract-configured Trigger restored or registered in a specific slot,
    /// used by hr-host to adopt its static configuration plans by slot instead
    /// of registering a duplicate generation over recovered state.
    pub fn contract_trigger_at(&self, slot: usize) -> Option<(Handle, std::sync::Arc<crate::contract::TriggerConfig>, crate::Ring, crate::Rights)> {
        let kernel = self.harness.kernel();
        let s = kernel.slots.get(slot)?;
        let config = s.config.clone()?;
        Some((Handle { kernel: kernel.id, slot, generation: s.generation }, config, s.ring, s.rights))
    }

    /// Number of device effects currently awaiting a receipt. Used by recovery
    /// reports/tests to prove old effects never rehydrate.
    pub fn pending_device_effects(&self) -> usize { self.bridge.pending() }

    /// Explicit, auditable resume of a restored Trigger. Recovery deliberately
    /// pauses every live restored instance; this is the only first-version API
    /// that clears that pause. Refuses stopped/revoked/expired/exhausted states
    /// and any stale handle or generation. It never rebases timers or replays work.
    /// Explicit administrative resume of every paused restored Trigger (for a
    /// host CLI `--recovery-resume` or an embedding host). Returns the number
    /// actually resumed; terminal/stopped instances are refused and stay so.
    pub fn resume_all_recovered(&mut self) -> usize {
        let paused: Vec<HandleCheckpoint> = self.recovery.as_ref().map(|r| r.paused_triggers.clone()).unwrap_or_default();
        let mut count = 0;
        for hc in paused {
            let h = Handle { kernel: hc.kernel, slot: hc.slot, generation: hc.generation };
            if crate::checkpoint::resume_restored_trigger(self.harness.kernel_mut(), h) {
                self.rebind_restored_voice(h);
                count += 1;
            }
        }
        count
    }

    /// Compact JSON view of recovered paused/live Trigger statuses for CLI/probes.
    pub fn recovery_status_snapshot(&self) -> serde_json::Value {
        // (JSON array; declared serde_json::Value for direct use in CLI output.)
        let handles: Vec<HandleCheckpoint> = self.recovery.as_ref().map(|r| r.restored_triggers.clone()).unwrap_or_default();
        let mut rows = Vec::new();
        for hc in handles {
            let h = Handle { kernel: hc.kernel, slot: hc.slot, generation: hc.generation };
            let status = self.harness.kernel().state(h).map(|s| s.status().as_str()).unwrap_or("gone");
            rows.push(json!({"label": crate::harness::id(h), "slot": hc.slot, "generation": hc.generation, "status": status}));
        }
        json!(rows)
    }

    pub fn resume_recovered(&mut self, handle: Handle) -> Result<(), String> {
        if !crate::checkpoint::resume_restored_trigger(self.harness.kernel_mut(), handle) {
            return Err("Trigger is not resumable: no eligible recovery pause for this generation".to_owned());
        }
        self.rebind_restored_voice(handle);
        Ok(())
    }

    /// Admission is not checkpointed. A voice-class Trigger explicitly resumed
    /// after recovery must reclaim its reserved lane before any later config
    /// edit happens, just as a live edit would refresh it.
    fn rebind_restored_voice(&mut self, handle: Handle) {
        let Some(config) = self.harness.kernel().config(handle).cloned() else {
            return;
        };
        if self.refresh_voice_budget(handle, &config) {
            let now = self.now;
            self.refuse_budget(handle, now);
        }
    }
}


const SELF_TEST_MARKER_KIND: &str = "hyperreactor.self_test_non_resumable.v1";
const SELF_TEST_GUIDANCE: &str = "This checkpoint was left by hr-host --self-test and is explicitly non-resumable diagnostic state (self-test stops the Trigger and does not create a recoverable paused snapshot). For a recoverable checkpoint, call Host::checkpoint_now() from an embedding host while the Trigger is running, stop that host, then use hr-host --recovery-check or --recovery-resume; see docs/RECOVERY.md section 2.1.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelfTestMarker { kind: String, revision: u64, sha256: String }

/// Companion non-resumability marker written by --self-test. Bound to exact
/// checkpoint bytes/revision so a later valid Host::checkpoint_now() save makes
/// an older marker stale without editing the valid checkpoint itself.
pub fn self_test_marker_path(checkpoint: &Path) -> PathBuf {
    let name = checkpoint.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "checkpoint".to_owned());
    checkpoint.with_file_name(format!("{name}.self-test.json"))
}

pub fn mark_self_test_checkpoint(checkpoint: &Path) -> Result<Option<PathBuf>, String> {
    let bytes = match std::fs::read(checkpoint) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read self-test checkpoint {}: {error}", checkpoint.display())),
    };
    let envelope = crate::checkpoint::decode_envelope(&bytes).map_err(|e| e.to_string())?;
    let marker = SelfTestMarker { kind: SELF_TEST_MARKER_KIND.to_owned(), revision: envelope.payload.revision, sha256: crate::checkpoint::hex_bytes(&crate::native::sha256(&bytes)) };
    let path = self_test_marker_path(checkpoint);
    let body = serde_json::to_vec(&marker).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| format!("cannot write self-test marker {}: {e}", path.display()))?;
    Ok(Some(path))
}

fn self_test_marker_refusal(checkpoint: &Path, bytes: &[u8], revision: u64) -> Result<Option<String>, String> {
    let path = self_test_marker_path(checkpoint);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read self-test marker {}: {error}", path.display())),
    };
    let marker: SelfTestMarker = serde_json::from_slice(&raw).map_err(|e| format!("invalid self-test marker {}: {e}", path.display()))?;
    let hash = crate::checkpoint::hex_bytes(&crate::native::sha256(bytes));
    if marker.kind == SELF_TEST_MARKER_KIND && marker.revision == revision && marker.sha256 == hash {
        return Ok(Some(format!("checkpoint {} is marked non-resumable. {SELF_TEST_GUIDANCE}", checkpoint.display())));
    }
    Ok(None)
}

/// Explicit refusal before any mutable recovery/resume setup when the selected
/// checkpoint is a --self-test artifact. Reads files only; never rewrites them.
pub fn self_test_artifact_refusal(config: &HostConfig) -> Option<String> {
    let path = config.checkpoint_startup_path().ok().flatten()?;
    let bytes = read_checkpoint_bytes(&path).ok()??;
    let envelope = crate::checkpoint::decode_envelope(&bytes).ok()?;
    match self_test_marker_refusal(&path, &bytes, envelope.payload.revision) {
        Ok(Some(reason)) => Some(reason), Ok(None) => None, Err(error) => Some(error),
    }
}

fn read_checkpoint_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot stat checkpoint {}: {error}", path.display())),
    };
    if meta.len() > crate::checkpoint::MAX_CHECKPOINT_BYTES { return Err("checkpoint exceeds size bound".to_owned()); }
    let file = std::fs::File::open(path)
        .map_err(|e| format!("cannot read checkpoint {}: {e}", path.display()))?;
    let bytes = crate::checkpoint::read_bounded(
        &file,
        crate::checkpoint::MAX_CHECKPOINT_BYTES,
        meta.len() as usize,
    )
    .map_err(|e| format!("cannot read checkpoint {}: {e}", path.display()))?;
    if bytes.len() as u64 > crate::checkpoint::MAX_CHECKPOINT_BYTES {
        return Err("checkpoint exceeds size bound".to_owned());
    }
    Ok(Some(bytes))
}

#[cfg(feature = "sqlite")]
fn inspect_archive_readonly(configured: Option<&str>, cp: &CheckpointPayload) -> Result<i64, String> {
    let saved = &cp.archive;
    let current = configured.map(str::trim).filter(|p| !p.is_empty());
    match (saved.path.as_deref(), current) {
        (Some(old), Some(now)) if normalized_path(old) == normalized_path(now) => {}
        (None, None) => {}
        (old, now) => return Err(format!("checkpoint archive mismatch: checkpoint expected {old:?}, configuration opens {now:?}")),
    }
    if saved.present && saved.path.as_deref().is_some_and(|p| !Path::new(p).exists()) {
        return Err("checkpoint archive mismatch: the archive file recorded by the checkpoint is missing".to_owned());
    }
    let Some(path) = current else {
        if saved.present || saved.visible_version > 0 || !saved.heads.is_empty() || saved.item_labels.is_some() {
            return Err("checkpoint archive mismatch: archive evidence exists but configuration has no durable archive path".to_owned());
        }
        return Ok(0);
    };
    if !Path::new(path).exists() {
        if saved.present || saved.visible_version > 0 || saved.item_labels.is_some() { return Err("checkpoint archive mismatch: the archive file is missing".to_owned()); }
        return Ok(0);
    }
    // SQLite's normal read-only WAL open still creates/maps -wal/-shm and can
    // rewrite the main header. An immutable URI query is truly byte-read-only:
    // no sidecar creation, no locks and no writes. It reads the quiescent main
    // archive file only; a live/uncheckpointed WAL may therefore fail closed as
    // stale evidence instead of being touched by this diagnostic command.
    let raw_path = path.replace('\\', "/");
    let mut encoded = String::new();
    for byte in raw_path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'.' | b'_' | b'-' | b'~') { encoded.push(byte as char); }
        else { encoded.push_str(&format!("%{byte:02X}")); }
    }
    let uri = if raw_path.starts_with('/') { format!("file://{encoded}?mode=ro&immutable=1") } else { format!("file:///{encoded}?mode=ro&immutable=1") };
    let db = rusqlite::Connection::open_with_flags(&uri, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI)
        .map_err(|e| format!("checkpoint archive mismatch: archive cannot be opened immutably: {e}"))?;
    db.busy_timeout(Duration::from_secs(1)).map_err(|e| format!("checkpoint archive mismatch: read-only archive busy timeout failed: {e}"))?;
    let tables: i64 = db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='checkpoints'", [], |r| r.get(0))
        .map_err(|e| format!("checkpoint archive mismatch: archive evidence cannot be read: {e}"))?;
    if tables == 0 {
        if saved.visible_version > 0 || !saved.heads.is_empty() || saved.present || saved.item_labels.is_some() {
            return Err("checkpoint archive mismatch: archive has no checkpoints table".to_owned());
        }
        return Ok(0);
    }
    let visible = crate::history::Archive::durable_node_max_from_db(&db)
        .map_err(|e| format!("checkpoint archive mismatch: archive evidence cannot be read: {e:?}"))?;
    for node in cp.kernel.slots.iter().filter_map(|slot| slot.recipe.as_ref()?.prefix_node) {
        let present: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM checkpoints WHERE id=?1)", [node], |r| r.get(0))
            .map_err(|e| format!("checkpoint archive mismatch: prefix node {node} cannot be read: {e}"))?;
        if !present {
            return Err(format!("checkpoint archive mismatch: prefix node {node} is unavailable"));
        }
    }
    for recipe in cp.kernel.slots.iter().filter_map(|slot| slot.recipe.as_ref()) {
        let Some(depth) = recipe.rewind_depth else { continue; };
        let node = recipe.prefix_node.or(recipe.anchor_node).ok_or("missing rewind prefix")?;
        let valid: bool = db.query_row(
            "WITH RECURSIVE prefix(id, parent, distance) AS (
                SELECT id, parent, 0 FROM checkpoints WHERE id = ?1
                UNION ALL
                SELECT c.id, c.parent, p.distance + 1 FROM prefix p
                JOIN checkpoints c ON c.id = p.parent
                WHERE c.id < p.id AND p.distance < ?2
            ) SELECT EXISTS(SELECT 1 FROM prefix WHERE distance = ?2)",
            [node, depth as i64], |row| row.get(0),
        ).map_err(|e| format!("cannot validate checkpoint rewind depth: {e}"))?;
        if !valid {
            return Err(format!("checkpoint rewind depth {depth} exceeds the prefix chain"));
        }
    }
    for expected in &saved.heads {
        let present: i64 = db.query_row("SELECT COUNT(*) FROM checkpoints WHERE id=?1", rusqlite::params![expected.node], |r| r.get(0))
            .map_err(|e| format!("checkpoint archive mismatch: saved head node {} cannot be read: {e}", expected.node))?;
        if present == 0 {
            return Err(format!("checkpoint archive mismatch: Trigger slot {} generation {} saved head node {} is unavailable", expected.handle.slot, expected.handle.generation, expected.node));
        }
    }
    if let Some(saved_labels) = &saved.item_labels {
        // Same revision => every saved count/audit-highwater/digest must match
        // the archive's current metadata exactly; a strictly newer revision is
        // legal post-checkpoint label/edit state and stays archive-authoritative.
        // Use the exact live computation helper so explicit-resume check_archive
        // and immutable operator inspection cannot drift in digest or rules.
        let current = crate::history::Archive::item_label_evidence_from_db(&db)
            .map_err(|e| format!("checkpoint archive mismatch: item-label evidence cannot be read: {e:?}"))?;
        if saved_labels.revision > current.revision {
            return Err(format!("checkpoint archive mismatch: archive item-label revision {} is older than checkpoint evidence {}", current.revision, saved_labels.revision));
        }
        if saved_labels.revision == current.revision && current != *saved_labels {
            return Err(format!("checkpoint archive mismatch: archive item-label state at revision {} differs from checkpoint evidence", current.revision));
        }
    }
    check_archive_watermark(visible, saved)
}

#[cfg(not(feature = "sqlite"))]
fn inspect_archive_readonly(_configured: Option<&str>, cp: &CheckpointPayload) -> Result<i64, String> {
    let saved = &cp.archive;
    if saved.present || saved.visible_version > 0 || !saved.heads.is_empty() || saved.item_labels.is_some() {
        return Err("checkpoint contains archive evidence but this build has no archive support".to_owned());
    }
    Ok(0)
}

fn validate_planned_static(checkpoint: &CheckpointPayload, planned: &[super::config::PlannedTrigger]) -> Result<(), String> {
    for trigger in planned.iter().filter(|trigger| !trigger.managed) {
        let Some(saved) = checkpoint.kernel.slots.iter().find(|slot| slot.slot == trigger.slot) else {
            return Err(format!("triggers[{}]: the recovered checkpoint has no contract Trigger in this configured static slot; refusing to silently replace recovered state", trigger.index));
        };
        let mut recovered_value = saved.config.clone();
        let mut planned_value = trigger.config.to_value();
        recovered_value.as_object_mut().and_then(|m| m.remove("identity"));
        planned_value.as_object_mut().and_then(|m| m.remove("identity"));
        let ring = match trigger.ring { crate::Ring::System => "system", crate::Ring::Supervisor => "supervisor", crate::Ring::Reactor => "reactor" };
        if recovered_value != planned_value || saved.ring != ring || saved.rights != trigger.rights.bits() {
            return Err(format!("triggers[{}]: the configured static Trigger differs from the recovered definition/Ring/Rights; refusing to silently replace recovered state", trigger.index));
        }
    }
    Ok(())
}

/// Pure read-only operator inspection of a durable recovery checkpoint.
/// Reads checkpoint bytes and (with sqlite) opens the archive read-only; never
/// takes the checkpoint ownership lock, writes a checkpoint, opens an archive
/// writer, runs migrations, registers Triggers or drives Host::step.
/// Returns Ok(None) when no checkpoint exists yet.
pub fn inspect_recovery_checkpoint(config: &HostConfig, planned: &[super::config::PlannedTrigger]) -> Result<Option<RecoveryInspection>, String> {
    let Some(path) = config.checkpoint_startup_path()? else { return Ok(None); };
    let Some(bytes) = read_checkpoint_bytes(&path)? else { return Ok(None); };
    let envelope = crate::checkpoint::decode_envelope(&bytes).map_err(|e| e.to_string())?;
    let cp = envelope.payload;
    if cp.schema_version != SCHEMA_VERSION { return Err(format!("unsupported checkpoint schema version {}", cp.schema_version)); }
    if cp.saved_at_us > 0 && config.recovery.on_restart != super::config::RecoveryRestartMode::Pause {
        return Err("recovery.on_restart is not pause; schema v1 only implements safe pause".to_owned());
    }
    if let Some(reason) = self_test_marker_refusal(&path, &bytes, cp.revision)? { return Err(reason); }
    validate_prefix_nodes(&cp)?;
    let visible = inspect_archive_readonly(config.archive.path.as_deref(), &cp)?;
    validate_p05_credentials(&cp.harness, &cp.host)?;
    validate_planned_static(&cp, planned)?;
    // Apply the same capacity check as Host::try_new before accepting routes.
    let mut kernel = crate::Kernel::new(config.concurrency.slots);
    let (handles, _) = restore_with_tools(config, &mut kernel, &cp)?;
    let mut paused = Vec::new();
    for h in &handles {
        let handle = Handle { kernel: h.kernel, slot: h.slot, generation: h.generation };
        if kernel.state(handle).is_some_and(|state| state.status() == crate::contract::Status::Paused) { paused.push(h.clone()); }
    }
    let report = report_for_checkpoint(&cp, handles.clone(), paused, visible);
    let mut rows = Vec::new();
    for h in &handles {
        let handle = Handle { kernel: h.kernel, slot: h.slot, generation: h.generation };
        let status = kernel.state(handle).map(|state| state.status().as_str()).unwrap_or("gone");
        rows.push(json!({"label": crate::harness::id(handle), "slot": h.slot, "generation": h.generation, "status": status}));
    }
    let persisted_device_receipts = PersistedDeviceReceipts::from_raw(&cp.pending.device_records);
    Ok(Some(RecoveryInspection { report, before: json!(rows), persisted_device_receipts }))
}

#[cfg(test)]
mod persisted_receipt_projection_tests {
    use super::*;
    use crate::checkpoint::{DeviceActionId, DeviceOutcome};

    fn raw(count: usize) -> Vec<DeviceRecord> {
        (0..count).map(|i| DeviceRecord {
            id: DeviceActionId { session: 7, stream: (0, i as u64), call: i as u32 },
            trigger: HandleCheckpoint { kernel: 0, slot: 0, generation: 1 },
            round: Some(i as u64 + 1),
            effect_id: i as u64 + 11,
            invocation: None,
            ticket: Some(i as u64 + 101),
            outcome: if i + 1 == count { DeviceOutcome::Pending } else { DeviceOutcome::Applied },
            at_us: i as u64 + 1000,
        }).collect()
    }

    #[test]
    fn empty_and_shape_valid_257_are_returned_in_stored_order_without_reclassification() {
        assert_eq!(PersistedDeviceReceipts::from_raw(&[]), PersistedDeviceReceipts::default());
        let records = raw(257);
        let projection = PersistedDeviceReceipts::from_raw(&records);
        assert_eq!((projection.total, projection.returned, projection.omitted), (257, 257, 0));
        assert_eq!(projection.records, records);
        let value = serde_json::to_value(&projection).unwrap();
        assert_eq!(value["total"], json!(257));
        assert_eq!(value["returned"], json!(257));
        assert_eq!(value["omitted"], json!(0));
        assert_eq!(value["records"][256]["outcome"], json!("pending"));
        let keys: Vec<_> = value["records"][0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["at_us", "effect_id", "id", "invocation", "outcome", "round", "ticket", "trigger"]);
    }

    #[test]
    fn display_tail_512_metadata_accounts_for_every_omitted_raw_record() {
        assert_eq!(PERSISTED_DEVICE_RECEIPTS_DISPLAY_LIMIT, 512);
        let records = raw(520);
        let projection = PersistedDeviceReceipts::from_raw(&records);
        assert_eq!((projection.total, projection.returned, projection.omitted), (520, 512, 8));
        assert_eq!(projection.records, records[8..]);
        assert_eq!(projection.records.first().unwrap().effect_id, 19);
        assert_eq!(projection.records.last().unwrap().at_us, 1519);
        assert_eq!(projection.records.last().unwrap().outcome, DeviceOutcome::Pending);
    }
}
