//! Read-only provenance surface: the optional Functions tool trace (P06/G-16).
//!
//! Every query is bounded JSON, never emits, never calls the model/device and
//! never writes the archive. Archive node/edits/who_can are metadata only and
//! run under the existing archive ACL plus the caller's contract read grants.
//! round/failures/config_changes come from the pre-redacted bounded AuditIndex.
//! Unauthorized and nonexistent archive nodes both return the same NotAuthorized
//! receipt. Ring 2 never sees this tool; Ring 0/1 need the explicit host opt-in
//! and this Trigger's Functions core menu must actually offer it.

use super::{
    Host,
    audit_index::{AuditRecord, AuditStats},
    intents::Queued,
    llm::ModelRound,
};
use crate::{Handle, Ring};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::PoisonError;

#[cfg(feature = "sqlite")]
use crate::{
    archive_host::{Error as ArchiveError, RoundRef},
    history::{Grant, NodeTrace, Scope, Verb},
};

/// Maximum number of records returned by a list op; failures/config_changes can
/// additionally choose a lower limit in 1..=50. Larger requested limits are
/// rejected, not silently clamped.
pub const MAX_ITEMS: usize = 50;
/// Default list length when limit is omitted.
pub const DEFAULT_LIMIT: usize = 20;
/// Maximum serialized tool result bytes (including the audit stats envelope).
pub const MAX_RESULT_BYTES: usize = 64 * 1024;
/// Maximum lineage ids / summarized edit operations in one item.
const MAX_STRUCTURE_ITEMS: usize = 64;

#[derive(Debug)]
struct Viewer {
    trusted: bool,
    caller: Option<Handle>,
    ring: Ring,
}

impl Viewer {
    fn model(caller: Handle, ring: Ring) -> Self {
        Self {
            trusted: false,
            caller: Some(caller),
            ring,
        }
    }

    fn trusted() -> Self {
        Self {
            trusted: true,
            caller: None,
            ring: Ring::System,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TraceVerb {
    Read,
    Edit,
    Write,
}

impl TraceVerb {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "read" => Some(Self::Read),
            "edit" => Some(Self::Edit),
            "write" => Some(Self::Write),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Write => "write",
        }
    }

    #[cfg(feature = "sqlite")]
    fn archive(self) -> Verb {
        match self {
            Self::Read => Verb::Read,
            Self::Edit => Verb::Edit,
            Self::Write => Verb::Write,
        }
    }
}

#[derive(Debug)]
enum Query {
    Node {
        node: i64,
    },
    Edits {
        node: i64,
    },
    WhoCan {
        node: i64,
        verb: Option<TraceVerb>,
        scope: String,
    },
    Round {
        round: u64,
    },
    Failures {
        trigger: Option<String>,
        since: u64,
        limit: usize,
    },
    ConfigChanges {
        trigger: Option<String>,
        limit: usize,
    },
}

enum TriggerFilter {
    All,
    One(Handle),
    NoneMatch,
}

fn reject(message: &'static str) -> Value {
    json!({"state": "Rejected", "error": message})
}

fn not_authorized() -> Value {
    json!({"state": "NotAuthorized", "error": "not authorized"})
}

fn not_wired(message: &'static str) -> Value {
    json!({"state": "NotWired", "error": message})
}

fn object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn only_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), Value> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(reject("trace: unsupported or duplicate argument"));
    }
    Ok(())
}

fn integer(value: &Value, positive: bool) -> Option<u64> {
    let n = value.as_u64()?;
    if positive && n == 0 {
        return None;
    }
    Some(n)
}

fn parse_request(raw: &Value) -> Result<Query, Value> {
    let map = object(raw).ok_or_else(|| reject("trace: arguments must be a JSON object"))?;
    let op = map
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| reject("trace: op is required"))?;
    match op {
        "node" => {
            only_keys(map, &["op", "node"])?;
            let node = map
                .get("node")
                .and_then(|v| integer(v, true))
                .and_then(|n| i64::try_from(n).ok())
                .ok_or_else(|| reject("trace: node must be a positive integer"))?;
            Ok(Query::Node { node })
        }
        "edits" => {
            only_keys(map, &["op", "node"])?;
            let node = map
                .get("node")
                .and_then(|v| integer(v, true))
                .and_then(|n| i64::try_from(n).ok())
                .ok_or_else(|| reject("trace: node must be a positive integer"))?;
            Ok(Query::Edits { node })
        }
        "who_can" => {
            only_keys(map, &["op", "node", "verb", "scope"])?;
            let node = map
                .get("node")
                .and_then(|v| integer(v, true))
                .and_then(|n| i64::try_from(n).ok())
                .ok_or_else(|| reject("trace: node must be a positive integer"))?;
            let verb = match map.get("verb") {
                Some(value) => Some(
                    value
                        .as_str()
                        .and_then(TraceVerb::parse)
                        .ok_or_else(|| reject("trace: verb must be read, edit or write"))?,
                ),
                None => None,
            };
            let scope = match map.get("scope") {
                Some(value) => match value.as_str() {
                    Some("self") => "self",
                    Some("all") => "all",
                    _ => return Err(reject("trace: scope must be self or all")),
                },
                None => "default",
            };
            Ok(Query::WhoCan {
                node,
                verb,
                scope: scope.to_owned(),
            })
        }
        "round" => {
            only_keys(map, &["op", "round"])?;
            let round = map
                .get("round")
                .and_then(|v| integer(v, true))
                .ok_or_else(|| reject("trace: round must be a positive integer"))?;
            Ok(Query::Round { round })
        }
        "failures" => {
            only_keys(map, &["op", "trigger", "since", "limit"])?;
            let trigger = match map.get("trigger") {
                Some(value) => Some(
                    value
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 64)
                        .ok_or_else(|| reject("trace: trigger must be a short Trigger label"))?
                        .to_owned(),
                ),
                None => None,
            };
            let since = match map.get("since") {
                Some(value) => integer(value, false)
                    .ok_or_else(|| reject("trace: since must be a non-negative integer"))?,
                None => 0,
            };
            let limit = match map.get("limit") {
                Some(value) => integer(value, true)
                    .filter(|n| *n <= MAX_ITEMS as u64)
                    .map(|n| n as usize)
                    .ok_or_else(|| reject("trace: limit must be between 1 and 50"))?,
                None => DEFAULT_LIMIT,
            };
            Ok(Query::Failures {
                trigger,
                since,
                limit,
            })
        }
        "config_changes" => {
            only_keys(map, &["op", "trigger", "limit"])?;
            let trigger = match map.get("trigger") {
                Some(value) => Some(
                    value
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 64)
                        .ok_or_else(|| reject("trace: trigger must be a short Trigger label"))?
                        .to_owned(),
                ),
                None => None,
            };
            let limit = match map.get("limit") {
                Some(value) => integer(value, true)
                    .filter(|n| *n <= MAX_ITEMS as u64)
                    .map(|n| n as usize)
                    .ok_or_else(|| reject("trace: limit must be between 1 and 50"))?,
                None => DEFAULT_LIMIT,
            };
            Ok(Query::ConfigChanges { trigger, limit })
        }
        _ => Err(reject("trace: unknown op")),
    }
}

fn ok_envelope(op: &str, data: Value, truncated: bool, audit: &Value) -> Value {
    json!({
        "state": "Ok",
        "op": op,
        "data": data,
        "truncated": truncated,
        "audit": audit,
    })
}

fn json_within_limit(value: &Value, limit: usize) -> bool {
    struct LimitCounter {
        written: usize,
        limit: usize,
    }
    impl std::io::Write for LimitCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self.written.checked_add(buf.len()) {
                Some(total) if total <= self.limit => {
                    self.written = total;
                    Ok(buf.len())
                }
                _ => Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = LimitCounter { written: 0, limit };
    serde_json::to_writer(&mut counter, value).is_ok()
}

/// Serialize a list op and enforce the byte cap. If the envelope is too large,
/// drop trailing items and mark the result truncated. Order is never changed.
fn bounded_items(
    op: &str,
    key: &str,
    mut items: Vec<Value>,
    mut truncated: bool,
    audit: &Value,
) -> Value {
    loop {
        let mut data = Map::new();
        data.insert(key.to_owned(), Value::Array(items));
        let mut out = ok_envelope(op, Value::Object(data), truncated, audit);
        if json_within_limit(&out, MAX_RESULT_BYTES) {
            return out;
        }
        let Value::Array(mut trimmed) = out["data"][key].take() else {
            return reject("trace: result exceeds byte limit");
        };
        if trimmed.is_empty() {
            return reject("trace: result exceeds byte limit");
        }
        trimmed.pop();
        items = trimmed;
        truncated = true;
    }
}

fn record_json(record: &AuditRecord) -> Value {
    let trigger = record.trigger.map(|trigger| {
        json!({
            "kernel": trigger.kernel,
            "slot": trigger.slot,
            "generation": trigger.generation,
            "label": trigger.label(),
        })
    });
    json!({
        "seq": record.seq,
        "at_us": record.at_us,
        "kind": record.kind,
        "trigger": trigger,
        "round": record.round,
        "data": record.data,
    })
}

fn safe_meta(text: &str, max: usize) -> Option<String> {
    if text.is_empty() || text.len() > max {
        return None;
    }
    text.bytes()
        .all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'
                )
        })
        .then(|| text.to_owned())
}

fn ring_name(ring: Ring) -> &'static str {
    match ring {
        Ring::System => "system",
        Ring::Supervisor => "supervisor",
        Ring::Reactor => "reactor",
    }
}

fn trigger_allowed(host: &Host, viewer: &Viewer, target: Handle) -> bool {
    if viewer.trusted {
        return true;
    }
    let Some(caller) = viewer.caller else {
        return false;
    };
    caller == target || host.harness().contract_reads(caller, target)
}

#[cfg(feature = "sqlite")]
fn archive_round(viewer: &Viewer, node: i64) -> Result<RoundRef, Value> {
    if viewer.trusted {
        Ok(RoundRef::host(node))
    } else {
        let caller = viewer.caller.ok_or_else(not_authorized)?;
        Ok(RoundRef::trigger(caller, viewer.ring, node))
    }
}

#[cfg(feature = "sqlite")]
fn archive_node(host: &Host, viewer: &Viewer, node: i64) -> Result<Option<NodeTrace>, Value> {
    let round = archive_round(viewer, node)?;
    host.archive()
        .trace_node(&round, node)
        .map_err(archive_error)
}

#[cfg(feature = "sqlite")]
fn archive_error(error: ArchiveError) -> Value {
    match error {
        ArchiveError::NotAuthorized => not_authorized(),
        ArchiveError::NoArchive => not_wired("this host has no context archive"),
        ArchiveError::NotWired(_) => not_wired("archive is not wired"),
        _ => not_wired("archive is not available for provenance queries"),
    }
}

#[cfg(feature = "sqlite")]
fn node_receipt(host: &Host, viewer: &Viewer, node: i64) -> Value {
    let audit = audit_json(host);
    let Some(info) = (match archive_node(host, viewer, node) {
        Ok(info) => info,
        Err(error) => return error,
    }) else {
        return not_authorized();
    };
    let mut lineage = info.lineage.clone();
    let truncated = lineage.len() > MAX_STRUCTURE_ITEMS;
    if truncated {
        lineage.truncate(MAX_STRUCTURE_ITEMS);
    }
    let data = json!({
        "id": info.id,
        "parent": info.parent,
        "edited_from": info.edited_from,
        "edited_into": info.edited_into,
        "trigger": info.trigger.as_deref().and_then(|s| safe_meta(s, 96)),
        "ring": info.ring.map(ring_name),
        "creator": info.creator.as_deref().and_then(|s| safe_meta(s, 96)),
        "clearance": info.clearance,
        "created": info.created,
        "lineage": lineage,
    });
    let out = ok_envelope("node", data, truncated, &audit);
    if serde_json::to_vec(&out)
        .map(|bytes| bytes.len() > MAX_RESULT_BYTES)
        .unwrap_or(true)
    {
        reject("trace: result exceeds byte limit")
    } else {
        out
    }
}

#[cfg(feature = "sqlite")]
fn summarize_ops(raw: &str) -> (Vec<Value>, bool) {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return (vec![json!({"op": "other"})], true);
    };
    let mut truncated = items.len() > MAX_STRUCTURE_ITEMS;
    let mut out = Vec::new();
    for item in items.iter().take(MAX_STRUCTURE_ITEMS) {
        let Some(map) = item.as_object() else {
            out.push(json!({"op": "other"}));
            truncated = true;
            continue;
        };
        if let Some(Value::Number(count)) = map.get("Keep") {
            out.push(json!({"op": "Keep", "count": count}));
        } else if let Some(Value::Number(count)) = map.get("Delete") {
            out.push(json!({"op": "Delete", "count": count}));
        } else if let Some(Value::Array(pair)) = map.get("Edit") {
            let count = pair.first().cloned().unwrap_or(Value::Null);
            let bytes = pair
                .get(1)
                .and_then(Value::as_str)
                .map(str::len)
                .unwrap_or(0);
            // Replacement text is deliberately never echoed, even to a reader
            // who could read both nodes; only the shape and byte count remain.
            out.push(json!({"op": "Edit", "count": count, "replacement_bytes": bytes}));
        } else {
            out.push(json!({"op": "other"}));
            truncated = true;
        }
    }
    (out, truncated)
}

#[cfg(feature = "sqlite")]
fn edits_receipt(host: &Host, viewer: &Viewer, node: i64) -> Value {
    let audit = audit_json(host);
    let round = match archive_round(viewer, node) {
        Ok(round) => round,
        Err(error) => return error,
    };
    let rows = match host.archive().trace_edits(&round, node) {
        Ok(Some(rows)) => rows,
        Ok(None) => return not_authorized(),
        Err(error) => return archive_error(error),
    };
    let mut truncated = rows.len() > MAX_ITEMS;
    let mut edits = Vec::new();
    for row in rows.iter().take(MAX_ITEMS) {
        if row.len() < 14 {
            truncated = true;
            continue;
        }
        let num = |i: usize| row.get(i).and_then(Value::as_i64);
        let text = |i: usize| row.get(i).and_then(Value::as_str).unwrap_or("");
        let (ops, ops_truncated) = summarize_ops(text(7));
        if ops_truncated {
            truncated = true;
        }
        edits.push(json!({
            "id": num(0),
            "node": num(1),
            "source": num(2),
            "target": row.get(3).and_then(Value::as_i64),
            "kind": safe_meta(text(4), 16),
            "pos": num(5),
            "part": num(6),
            "ops": ops,
            "actor": safe_meta(text(8), 96),
            "authority": safe_meta(text(9), 512),
            "edit_grant": num(10),
            "read_grant": num(11),
            "write_grant": num(12),
            "at": num(13),
        }));
    }
    let data = json!({"node": node, "edits": edits});
    let out = ok_envelope("edits", data, truncated, &audit);
    if serde_json::to_vec(&out)
        .map(|bytes| bytes.len() > MAX_RESULT_BYTES)
        .unwrap_or(true)
    {
        reject("trace: result exceeds byte limit")
    } else {
        out
    }
}

#[cfg(feature = "sqlite")]
fn grant_json(grant: &Grant) -> Value {
    json!({
        "id": grant.id,
        "holder": safe_meta(&grant.holder, 96),
        "verb": grant.verb.name(),
        "scope": if grant.scope == Scope::Node { "node" } else { "branch" },
        "node": grant.node,
        "fields": grant.fields.clone(),
        "issuer": safe_meta(&grant.issuer, 96),
        "derived_from": grant.derived_from,
        "at": grant.at,
    })
}

#[cfg(feature = "sqlite")]
fn who_can_receipt(
    host: &Host,
    viewer: &Viewer,
    node: i64,
    verb: Option<TraceVerb>,
    scope: &str,
) -> Value {
    let audit = audit_json(host);
    let info = match archive_node(host, viewer, node) {
        Ok(Some(info)) => info,
        Ok(None) => return not_authorized(),
        Err(error) => return error,
    };
    let ask_all = viewer.trusted || scope == "all";
    let mut include_all = viewer.trusted;
    if !viewer.trusted && ask_all {
        if viewer.ring == Ring::Reactor {
            return not_authorized();
        }
        // Explicit manage-read: a live contract manage grant for whole-target
        // read on the Trigger that produced the node. Ring alone never counts.
        let allowed = match (viewer.caller, info.trigger.as_deref()) {
            (Some(caller), Some(trigger)) => host
                .harness()
                .resolve(trigger)
                .ok()
                .is_some_and(|target| host.harness().contract_manages_read(caller, target)),
            _ => false,
        };
        if !allowed {
            return not_authorized();
        }
        include_all = true;
    }
    let round = match archive_round(viewer, node) {
        Ok(round) => round,
        Err(error) => return error,
    };
    let grants = match host.archive().trace_grants(&round, include_all) {
        Ok(grants) => grants,
        Err(error) => return archive_error(error),
    };
    let branch = host.archive().branch_root(node).unwrap_or(node);
    let matched: Vec<&Grant> = grants
        .iter()
        .filter(|grant| verb.is_none_or(|v| grant.verb == v.archive()))
        .filter(|grant| match grant.scope {
            Scope::Node => grant.node == node,
            Scope::Branch => grant.node == branch,
        })
        .collect();
    let truncated = matched.len() > MAX_ITEMS;
    let items: Vec<Value> = matched
        .iter()
        .take(MAX_ITEMS)
        .map(|grant| grant_json(grant))
        .collect();
    let data = json!({
        "node": node,
        "verb": verb.map(TraceVerb::name),
        "scope": if include_all { "all" } else { "self" },
        "grants": items,
    });
    let out = ok_envelope("who_can", data, truncated, &audit);
    if serde_json::to_vec(&out)
        .map(|bytes| bytes.len() > MAX_RESULT_BYTES)
        .unwrap_or(true)
    {
        let mut bounded = bounded_items("who_can", "grants", items, true, &audit);
        bounded["data"]["node"] = json!(node);
        bounded["data"]["verb"] = json!(verb.map(TraceVerb::name));
        bounded["data"]["scope"] = json!(if include_all { "all" } else { "self" });
        bounded
    } else {
        out
    }
}

fn audit_json(host: &Host) -> Value {
    host.audit_index
        .as_ref()
        .map(|index| {
            index
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .stats_json()
        })
        .unwrap_or(Value::Null)
}

fn snapshot(host: &Host) -> Option<(Vec<AuditRecord>, Value)> {
    let index = host.audit_index.as_ref()?;
    let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
    Some((guard.snapshot(), guard.stats_json()))
}

fn record_owner(record: &AuditRecord, owners: &HashMap<u64, Handle>) -> Option<Handle> {
    if let Some(trigger) = record.trigger {
        return Some(trigger.to_handle());
    }
    let data = record.data.as_object()?;
    for key in ["root_round", "parent_round"] {
        if let Some(round) = data.get(key).and_then(Value::as_u64)
            && let Some(owner) = owners.get(&round)
        {
            return Some(*owner);
        }
    }
    None
}

fn resolve_trigger_filter(
    host: &Host,
    viewer: &Viewer,
    trigger: Option<&str>,
) -> Result<TriggerFilter, Value> {
    let Some(name) = trigger else {
        return Ok(TriggerFilter::All);
    };
    let Ok(target) = host.harness().resolve(name) else {
        // Unknown and unauthorized both behave as no results; no existence leak.
        return Ok(TriggerFilter::NoneMatch);
    };
    if !trigger_allowed(host, viewer, target) {
        return Ok(TriggerFilter::NoneMatch);
    }
    Ok(TriggerFilter::One(target))
}

fn round_receipt(host: &Host, viewer: &Viewer, round: u64) -> Value {
    let Some((records, audit)) = snapshot(host) else {
        return not_wired("audit.query_enabled is false");
    };
    let mut owners: HashMap<u64, Handle> = HashMap::new();
    for record in &records {
        if let (Some(id), Some(trigger)) = (record.round, record.trigger) {
            owners.entry(id).or_insert_with(|| trigger.to_handle());
        }
    }
    let mut matched = Vec::new();
    let mut truncated = false;
    for record in &records {
        let by_round = record.round == Some(round);
        let by_root = record.data.get("root_round").and_then(Value::as_u64) == Some(round);
        if !by_round && !by_root {
            continue;
        }
        let Some(owner) = record_owner(record, &owners) else {
            continue;
        };
        if !trigger_allowed(host, viewer, owner) {
            continue;
        }
        if matched.len() >= MAX_ITEMS {
            truncated = true;
            break;
        }
        matched.push(record_json(record));
    }
    let data = json!({"round": round, "events": matched});
    let mut out = ok_envelope("round", data, truncated, &audit);
    if json_within_limit(&out, MAX_RESULT_BYTES) {
        out
    } else {
        let items = match out["data"]["events"].take() {
            Value::Array(items) => items,
            _ => Vec::new(),
        };
        let mut bounded = bounded_items("round", "events", items, true, &audit);
        bounded["data"]["round"] = json!(round);
        bounded
    }
}

fn failure_receipt(
    host: &Host,
    viewer: &Viewer,
    trigger: Option<&str>,
    since: u64,
    limit: usize,
) -> Value {
    let Some((records, audit)) = snapshot(host) else {
        return not_wired("audit.query_enabled is false");
    };
    let filter = match resolve_trigger_filter(host, viewer, trigger) {
        Ok(filter) => filter,
        Err(error) => return error,
    };
    let mut items = Vec::new();
    let mut truncated = false;
    for record in &records {
        if !record.failure || record.seq <= since {
            continue;
        }
        let Some(owner) = record.trigger.map(|trigger| trigger.to_handle()) else {
            continue;
        };
        match &filter {
            TriggerFilter::All => {
                if !trigger_allowed(host, viewer, owner) {
                    continue;
                }
            }
            TriggerFilter::One(target) => {
                if owner != *target {
                    continue;
                }
            }
            TriggerFilter::NoneMatch => continue,
        }
        if items.len() >= limit {
            truncated = true;
            break;
        }
        items.push(record_json(record));
    }
    bounded_items("failures", "failures", items, truncated, &audit)
}

fn config_changes_receipt(
    host: &Host,
    viewer: &Viewer,
    trigger: Option<&str>,
    limit: usize,
) -> Value {
    let Some((records, audit)) = snapshot(host) else {
        return not_wired("audit.query_enabled is false");
    };
    let filter = match resolve_trigger_filter(host, viewer, trigger) {
        Ok(filter) => filter,
        Err(error) => return error,
    };
    let mut items = Vec::new();
    let mut truncated = false;
    for record in &records {
        if !record.config_change {
            continue;
        }
        let Some(owner) = record.trigger.map(|trigger| trigger.to_handle()) else {
            continue;
        };
        match &filter {
            TriggerFilter::All => {
                if !trigger_allowed(host, viewer, owner) {
                    continue;
                }
            }
            TriggerFilter::One(target) => {
                if owner != *target {
                    continue;
                }
            }
            TriggerFilter::NoneMatch => continue,
        }
        if items.len() >= limit {
            truncated = true;
            break;
        }
        items.push(record_json(record));
    }
    bounded_items("config_changes", "changes", items, truncated, &audit)
}

fn query(host: &Host, raw: &Value, viewer: Viewer) -> Value {
    if host.audit_index.is_none() {
        return not_wired("audit.query_enabled is false");
    }
    let request = match parse_request(raw) {
        Ok(request) => request,
        Err(error) => return error,
    };
    match request {
        Query::Node { node } => {
            #[cfg(feature = "sqlite")]
            {
                node_receipt(host, &viewer, node)
            }
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = node;
                not_wired("this host has no context archive")
            }
        }
        Query::Edits { node } => {
            #[cfg(feature = "sqlite")]
            {
                edits_receipt(host, &viewer, node)
            }
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = node;
                not_wired("this host has no context archive")
            }
        }
        Query::WhoCan { node, verb, scope } => {
            #[cfg(feature = "sqlite")]
            {
                who_can_receipt(
                    host,
                    &viewer,
                    node,
                    verb,
                    if scope == "default" { "self" } else { &scope },
                )
            }
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = (node, verb, scope);
                not_wired("this host has no context archive")
            }
        }
        Query::Round { round } => round_receipt(host, &viewer, round),
        Query::Failures {
            trigger,
            since,
            limit,
        } => failure_receipt(host, &viewer, trigger.as_deref(), since, limit),
        Query::ConfigChanges { trigger, limit } => {
            config_changes_receipt(host, &viewer, trigger.as_deref(), limit)
        }
    }
}

impl Host {
    /// Stats for the bounded in-process audit index; None when audit is off.
    pub fn audit_stats(&self) -> Option<AuditStats> {
        self.audit_index
            .as_ref()
            .map(|index| index.lock().unwrap_or_else(PoisonError::into_inner).stats())
    }

    /// Trusted host/embedding read-only provenance query. Bypasses archive and
    /// Trigger read permissions like other host-root surfaces, returns all live
    /// grants for who_can, and is never reachable from a model tool call. The
    /// request uses the same bounded JSON ops and redacted audit index.
    pub fn trace_trusted(&self, request: &Value) -> Value {
        query(self, request, Viewer::trusted())
    }

    /// Functions trace tool handler. It must be actually offered to this
    /// round (opt-in + Functions + core menu); a hand-constructed call while
    /// disabled or on Ring 2 is refused before any query or state change.
    pub(crate) fn trace_intent(&mut self, round: &mut ModelRound, queued: &Queued, raw: &Value) {
        if self.audit_index.is_none() {
            round.refuse(queued, "trace is unavailable: audit.query_enabled=false");
            return;
        }
        let ring = self.kernel().ring(round.source);
        if ring == Some(Ring::Reactor) {
            round.refuse(queued, "trace is not offered to Ring 2");
            return;
        }
        if round.protocol != crate::inference::Protocol::Functions {
            round.refuse(queued, "trace is not offered in this protocol");
            return;
        }
        let offered = round
            .caller_twin
            .recipe
            .as_ref()
            .is_some_and(|recipe| recipe.offers_trace());
        if !offered {
            round.refuse(
                queued,
                "trace rejected: the tool is not offered to this round (Functions, host audit opt-in and input.tools.core=true are required)",
            );
            return;
        }
        let Some(ring) = ring else {
            round.refuse(
                queued,
                "trace is unavailable: the source Trigger no longer exists",
            );
            return;
        };
        let result = query(self, raw, Viewer::model(round.source, ring));
        // Structured denials (NotAuthorized/Rejected/NotWired) are normal tool
        // results, like SQL; they never abort the round and never mutate state.
        round.tool_result(queued, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_validation_rejects_raw_unknown_and_oversized_limits() {
        let audit = json!({});
        for request in [
            json!({"op": "node", "node": 1, "raw": true}),
            json!({"op": "node", "node": 0}),
            json!({"op": "node", "node": -1}),
            json!({"op": "node", "node": 1.5}),
            json!({"op": "edits"}),
            json!({"op": "failures", "limit": 51}),
            json!({"op": "config_changes", "limit": 0}),
            json!({"op": "failures", "since": -1}),
            json!({"op": "round", "round": "1"}),
            json!({"op": "unknown"}),
            json!("node"),
            json!(null),
        ] {
            let parsed = parse_request(&request);
            assert!(parsed.is_err(), "must reject: {request}");
            let receipt = parsed.err().unwrap();
            assert_eq!(receipt["state"], "Rejected", "{request} -> {receipt}");
            assert!(receipt.get("data").is_none());
        }
        let _ = audit;
        let valid = json!({"op": "failures", "limit": 50, "since": 0, "trigger": "T1"});
        assert!(matches!(
            parse_request(&valid),
            Ok(Query::Failures {
                limit: 50,
                since: 0,
                ..
            })
        ));
        let valid = json!({"op": "who_can", "node": 1, "verb": "edit", "scope": "all"});
        assert!(matches!(
            parse_request(&valid),
            Ok(Query::WhoCan {
                verb: Some(TraceVerb::Edit),
                ..
            })
        ));
    }

    #[test]
    fn byte_cap_trims_the_tail_and_sets_truncated_without_reordering() {
        let audit = json!({"capacity": 4096, "retained": 0, "recorded": 0, "dropped": 0});
        let items: Vec<Value> = (0..50)
            .map(|i| json!({"i": i, "pad": "x".repeat(1400)}))
            .collect();
        let out = bounded_items("failures", "failures", items, false, &audit);
        assert_eq!(out["state"], "Ok");
        assert_eq!(out["truncated"], true);
        assert!(serde_json::to_vec(&out).unwrap().len() <= MAX_RESULT_BYTES);
        let kept = out["data"]["failures"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < 50);
        for (index, item) in kept.iter().enumerate() {
            assert_eq!(
                item["i"],
                json!(index),
                "stable prefix must be kept in order"
            );
        }
    }
}
