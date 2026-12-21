//! Bounded, pre-redacted provenance audit index (P06/G-16).
//!
//! This is not a copy of the event bus. Raw host events may contain model
//! output, page text, SQL, tool arguments or provider errors. AuditIndex
//! keeps only an explicit structural projection: identifiers, numeric ids,
//! event/outcome enums, configuration paths (never before/after values),
//! and an error/reason category (never the free-form text). The projection
//! is built when the event is emitted, so sensitive values never become part
//! of the provenance surface.
//!
//! It is an in-process ring: bounded by audit.capacity, default 4096. Every
//! eviction increments dropped; nothing is written to disk and no lock is
//! held across I/O. The host installs its observer only when
//! audit.query_enabled is explicitly true.

use crate::obs::{ObsEvent, TriggerRef};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;

/// Default audit ring capacity. Independent from obs.bus_capacity.
pub const DEFAULT_CAPACITY: usize = 4096;
/// Hard upper bound accepted by HostConfig and by AuditIndex::new.
pub const MAX_CAPACITY: usize = 65_536;

/// One already-redacted structural event record.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct AuditRecord {
    /// Sequence assigned by the event bus.
    pub seq: u64,
    /// Monotonic host time injected at emission.
    pub at_us: u64,
    /// Stable event kind name.
    pub kind: String,
    /// Trigger attribution as a wire-safe reference; never raw data.
    pub trigger: Option<TriggerRef>,
    /// Host round attribution.
    pub round: Option<u64>,
    /// Whitelisted, redacted fields; see module docs.
    pub data: Value,
    /// True when this event reports a failure/refusal/uncertain outcome.
    pub failure: bool,
    /// True for trigger.config_changed.
    pub config_change: bool,
}

/// Counters for the bounded audit ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditStats {
    pub capacity: usize,
    pub retained: usize,
    /// Number of events accepted by the observer.
    pub recorded: u64,
    /// Records evicted because the ring was full (or skipped at capacity zero).
    pub dropped: u64,
    pub oldest_seq: Option<u64>,
    pub latest_seq: Option<u64>,
}

/// Bounded in-process ring of redacted audit records.
#[derive(Debug)]
pub struct AuditIndex {
    capacity: usize,
    entries: VecDeque<AuditRecord>,
    recorded: u64,
    dropped: u64,
    oldest_seq: Option<u64>,
    latest_seq: Option<u64>,
}

impl AuditIndex {
    /// A ring retaining at most capacity records (clamped to 1..=MAX_CAPACITY).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, MAX_CAPACITY);
        Self {
            capacity,
            entries: VecDeque::with_capacity(capacity.min(1024)),
            recorded: 0,
            dropped: 0,
            oldest_seq: None,
            latest_seq: None,
        }
    }

    /// Project and append one event. Called synchronously from the bus
    /// observer; O(1), no I/O, no waiting.
    pub fn record(&mut self, event: &ObsEvent) {
        let record = project(event);
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.recorded = self.recorded.saturating_add(1);
        self.latest_seq = Some(event.seq);
        self.entries.push_back(record);
        self.oldest_seq = self.entries.front().map(|record| record.seq);
        if self.entries.is_empty() {
            self.oldest_seq = None;
        }
    }

    pub fn stats(&self) -> AuditStats {
        AuditStats {
            capacity: self.capacity,
            retained: self.entries.len(),
            recorded: self.recorded,
            dropped: self.dropped,
            oldest_seq: self.oldest_seq,
            latest_seq: self.latest_seq,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// A stable, oldest-first copy of retained records. Small (<=65536
    /// records, each bounded); never waits for an external producer.
    pub fn snapshot(&self) -> Vec<AuditRecord> {
        self.entries.iter().cloned().collect()
    }

    pub fn stats_json(&self) -> Value {
        let stats = self.stats();
        json!({
            "capacity": stats.capacity,
            "retained": stats.retained,
            "recorded": stats.recorded,
            "dropped": stats.dropped,
            "oldest_seq": stats.oldest_seq,
            "latest_seq": stats.latest_seq,
        })
    }
}

/// Fields whose scalar values are structural identifiers or numbers. They are
/// host-controlled enum names, ids, timestamps and counts, never free text.
const SAFE_NUMBER_BOOL_FIELDS: &[&str] = &[
    "config_version",
    "version",
    "count",
    "feed",
    "frame_id",
    "next_due_us",
    "root_round",
    "parent_round",
    "invocation",
    "step",
    "effect_id",
    "wait_us",
    "waited_ms",
    "waited_us",
    "deadline_us",
    "started_us",
    "outcome_us",
    "device_end_us",
    "finished_us",
    "requested_version",
    "numeric_id",
    "tokens",
    "direct",
    "cascaded",
    "renew",
    "drained",
    "uncertain",
];

/// Fields that are host-generated identifiers or enum-like names. The
/// sanitizer accepts only a short safe ASCII token; anything else becomes
/// "other" rather than being copied.
const SAFE_TOKEN_FIELDS: &[&str] = &[
    "action", "actor", "branch", "function", "holder", "id", "kind", "level", "op", "origin",
    "program", "source", "status", "target", "to", "verb", "via", "from",
];

fn project(event: &ObsEvent) -> AuditRecord {
    let mut safe = Map::new();
    if let Some(data) = event.data.as_object() {
        for (key, value) in data {
            if key == "reason" || key == "error" {
                if let Some(text) = value.as_str() {
                    safe.insert(key.clone(), json!(reason_category(text)));
                } else if !value.is_null() {
                    safe.insert(key.clone(), json!("other"));
                }
                continue;
            }
            if key == "changes" {
                if let Some(paths) = config_paths(value) {
                    safe.insert("paths".to_owned(), json!(paths));
                }
                continue;
            }
            if key == "stream" || key == "frame_ids" || key == "child_rounds" {
                if let Some(values) = number_array(value) {
                    safe.insert(key.clone(), json!(values));
                }
                continue;
            }
            if key == "outcome" {
                let text = value
                    .as_str()
                    .map(outcome_category)
                    .unwrap_or_else(|| "other".to_owned());
                safe.insert("outcome".to_owned(), json!(text));
                continue;
            }
            if key == "path" {
                if let Some(path) = value.as_str() {
                    safe.insert("path".to_owned(), json!(path_component(path)));
                }
                continue;
            }
            if SAFE_NUMBER_BOOL_FIELDS.contains(&key.as_str()) {
                if value.is_boolean() || value.is_u64() || value.is_i64() {
                    safe.insert(key.clone(), value.clone());
                }
                continue;
            }
            if SAFE_TOKEN_FIELDS.contains(&key.as_str()) {
                if let Some(text) = value.as_str()
                    && let Some(token) = safe_token(text, 96)
                {
                    safe.insert(key.clone(), json!(token));
                }
                continue;
            }
            // Everything else is deliberately not copied: raw model/page/tool/
            // SQL/provider text, args, values and nested before/after records.
        }
    }
    let raw_outcome = event.data.get("outcome").and_then(Value::as_str);
    let raw_status = event.data.get("status").and_then(Value::as_str);
    AuditRecord {
        seq: event.seq,
        at_us: event.at_us,
        kind: sanitize_kind(event.kind.as_str()),
        trigger: event.trigger.map(TriggerRef::from_handle),
        round: event.round,
        data: Value::Object(safe),
        failure: is_failure(event.kind.as_str(), raw_outcome, raw_status, &event.data),
        config_change: event.kind.as_str() == "trigger.config_changed",
    }
}

fn sanitize_kind(kind: &str) -> String {
    safe_token(kind, 64).unwrap_or_else(|| "other".to_owned())
}

/// Keep only configured field paths; before/after values are never looked at.
fn config_paths(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    let mut paths = Vec::new();
    for item in items.iter().take(64) {
        if let Some(path) = item.get("path").and_then(Value::as_str) {
            paths.push(path_component(path));
        }
    }
    Some(paths)
}

fn path_component(path: &str) -> String {
    if path.is_empty() || path.len() > 160 {
        return "other".to_owned();
    }
    if path.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '[' | ']' | '*' | ':' | '@' | '/' | ',')
    }) {
        path.to_owned()
    } else {
        "other".to_owned()
    }
}

fn safe_token(text: &str, max: usize) -> Option<String> {
    if text.is_empty() || text.len() > max {
        return None;
    }
    (text.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b':' | b'@' | b'/' | b'=' | b';' | b',' | b'[' | b']'
            )
    }))
    .then(|| text.to_owned())
}

fn number_array(value: &Value) -> Option<Vec<u64>> {
    let items = value.as_array()?;
    if items.len() > 64 {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(item.as_u64()?);
    }
    Some(out)
}

/// Closed error/reason category. Raw free text (which may include model output,
/// page text, tool/SQL fragments, URLs or credentials) is never returned.
/// Matching uses only stable keywords and returns a fixed label.
pub fn reason_category(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    const TABLE: &[(&str, &str)] = &[
        ("not authorized", "permission"),
        ("unauthorized", "permission"),
        ("permission", "permission"),
        ("forbidden", "permission"),
        ("protected", "protected"),
        ("approval", "approval"),
        ("not offered", "not_offered"),
        ("withdraw", "withdrawn"),
        ("revoked", "revoked"),
        ("emergency stop", "estop"),
        ("estop", "estop"),
        ("cancelled", "cancelled"),
        ("canceled", "cancelled"),
        ("cancel", "cancelled"),
        ("timed out", "timeout"),
        ("timeout", "timeout"),
        ("deadline", "timeout"),
        ("clock", "clock"),
        ("stale", "stale"),
        ("not yet visible", "not_visible"),
        ("not wired", "not_wired"),
        ("no archive", "no_archive"),
        ("no context archive", "no_archive"),
        ("admission", "admission"),
        ("quota", "quota"),
        ("rate limit", "quota"),
        ("budget", "budget"),
        ("limit", "limit"),
        ("exhaust", "limit"),
        ("expired", "expired"),
        ("expiry", "expired"),
        ("not found", "not_found"),
        ("unknown", "unknown"),
        ("missing", "missing"),
        ("malformed", "malformed"),
        ("invalid", "invalid"),
        ("unsupported", "unsupported"),
        ("not implemented", "unsupported"),
        ("unavailable", "unavailable"),
        ("unreachable", "unavailable"),
        ("connection", "transport"),
        ("transport", "transport"),
        ("provider", "provider"),
        ("http", "transport"),
        ("disconnect", "transport"),
        ("stream", "transport"),
        ("assembly", "assembly"),
        ("scene", "scene"),
        ("conflict", "conflict"),
        ("closed", "closed"),
        ("stalled", "timeout"),
        ("refused", "refused"),
        ("rejected", "rejected"),
        ("failure", "failed"),
        ("failed", "failed"),
        ("error", "error"),
    ];
    for (needle, category) in TABLE {
        if lower.contains(needle) {
            return (*category).to_owned();
        }
    }
    "other".to_owned()
}

/// Keep only the leading result-enum identifier (Failed(Timeout) -> Failed,
/// Done(...) -> Done, Committed -> Committed). Details are never copied.
pub fn outcome_category(raw: &str) -> String {
    let head: String = raw
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(32)
        .collect();
    if head.is_empty() {
        "other".to_owned()
    } else {
        head
    }
}

fn is_failure(kind: &str, outcome: Option<&str>, status: Option<&str>, raw: &Value) -> bool {
    match kind {
        "round.aborted"
        | "effect.rejected"
        | "effect.uncertain"
        | "admission.denied"
        | "program.cancelled"
        | "estop"
        | "input.release_failed"
        | "macro.refused"
        | "intent.refused"
        | "tool.receipt_unsettled"
        | "context.edit.refused"
        | "budget.refused" => true,
        "macro.finished" => {
            raw.get("uncertain").and_then(Value::as_bool) == Some(true)
                || outcome.is_some_and(|text| {
                    text.starts_with("Failed")
                        || text.starts_with("Cancelled")
                        || text.starts_with("Aborted")
                })
        }
        "program.finished" => status.is_some_and(|text| {
            matches!(
                text,
                "failed" | "cancelled" | "Failed" | "Cancelled" | "ConditionFailed"
            )
        }),
        "round.finished" => outcome.is_some_and(|text| {
            text.starts_with("Failed")
                || text.starts_with("Cancelled")
                || text.starts_with("Aborted")
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::EventKind;

    fn event(kind: EventKind, data: Value) -> ObsEvent {
        ObsEvent::new(1_000, kind).with_data(data)
    }

    #[test]
    fn raw_sensitive_text_never_enters_the_projection() {
        let canary = "CANARY_SECRET_PAGE_TEXT_9f3d";
        let key = concat!("sk-", "CANARY-SECRET-KEY-123456");
        let event = event(
            EventKind::TriggerConfigChanged,
            json!({
                "version": 7,
                "actor": "T1",
                "changes": [{"path": "source.period_ms", "before": canary, "after": key}],
                "reason": format!("provider failed with {key} and {canary}"),
                "error": key,
                "tool_args": {"text": canary},
                "raw_output": canary,
            }),
        );
        let record = project(&event);
        let encoded = serde_json::to_string(&record).unwrap();
        assert!(!encoded.contains(canary), "{encoded}");
        assert!(!encoded.contains(key), "{encoded}");
        assert_eq!(record.data["paths"], json!(["source.period_ms"]));
        assert_eq!(record.data["reason"], json!("provider"));
        assert_eq!(record.data["error"], json!("other"));
        assert!(record.config_change);
        assert!(record.data.get("tool_args").is_none());
    }

    #[test]
    fn outcome_and_reason_are_closed_categories() {
        assert_eq!(outcome_category("Failed(Timeout)"), "Failed");
        assert_eq!(outcome_category("Done({text: secret})"), "Done");
        assert_eq!(outcome_category("CANARY secret with spaces"), "CANARY");
        assert_eq!(reason_category("stale edit: CANARY"), "stale");
        assert_eq!(reason_category("CANARY w/ spaces"), "other");
    }

    #[test]
    fn macro_failure_keeps_attribution_but_never_payload_or_detail() {
        let canary = "CANARY_MACRO_RESULT_PAYLOAD_71ac";
        let event = event(
            crate::obs::EventKind::Other("macro.finished".to_owned()),
            json!({
                "invocation": 9,
                "id": "click_t2",
                "version": 3,
                "kind": "program",
                "value": {"text": canary},
                "outcome": "Failed(Timeout)",
                "direct": false,
                "origin": "macro",
                "root_round": 11,
                "parent_round": 14,
                "started_us": 100,
                "outcome_us": 200,
                "device_end_us": 250,
                "finished_us": 260,
                "drained": true,
                "steps": [{"id": "secret-step", "reason": canary}],
                "reason": format!("timeout while reading {canary}"),
                "uncertain": false,
                "caller_round": 14,
            }),
        );
        let record = project(&event);
        assert!(record.failure);
        assert_eq!(record.data["outcome"], "Failed");
        assert_eq!(record.data["invocation"], 9);
        assert_eq!(record.data["root_round"], 11);
        assert_eq!(record.data["parent_round"], 14);
        assert_eq!(record.data["origin"], "macro");
        assert_eq!(record.data["id"], "click_t2");
        assert_eq!(record.data["reason"], "timeout");
        assert_eq!(record.data["version"], 3);
        assert!(record.data.get("value").is_none());
        assert!(record.data.get("steps").is_none());
        let text = serde_json::to_string(&record).unwrap();
        assert!(
            !text.contains(canary) && !text.contains("secret-step"),
            "{text}"
        );
    }

    #[test]
    fn ring_is_bounded_and_counts_evictions() {
        let mut index = AuditIndex::new(2);
        for seq in 1..=5 {
            let mut event = event(EventKind::RoundStarted, json!({"target": "llm"}));
            event.seq = seq;
            index.record(&event);
        }
        let stats = index.stats();
        assert_eq!(stats.capacity, 2);
        assert_eq!(stats.retained, 2);
        assert_eq!(stats.recorded, 5);
        assert_eq!(stats.dropped, 3);
        assert_eq!(stats.oldest_seq, Some(4));
        assert_eq!(stats.latest_seq, Some(5));
        let snap = index.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].seq, 4);
    }
}
