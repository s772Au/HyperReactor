//! Mapping from Responses stream events onto [`TransportEvent`].
//!
//! The event name is the JSON `type` field when present, otherwise the SSE
//! `event:` name. Every event the mapper does not know becomes
//! [`TransportEvent::Other`] and never interrupts the stream.
//!
//! The mapper keeps a little state so that `function_call_arguments.*` events
//! can be reported with the `call_id` the host needs to pair a result with
//! its call. A call is keyed by its `call_id`; `item_id` and `output_index`
//! only point at a call, and `output_index` is auxiliary: it resolves an
//! argument event only while exactly one call carries that index. Two calls
//! that share an index therefore stay two calls.
//!
//! A function call is reported complete exactly once, through
//! [`TransportEvent::FunctionArgsDone`], by whichever arrives first:
//! `response.function_call_arguments.done` or `response.output_item.done` for
//! a `function_call` item. `response.output_item.done` always also yields the
//! raw [`TransportEvent::ItemDone`].

use super::{TransportEvent, sanitize, sse::SseFrame};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// Upper bound on tracked function calls per response. Further calls are
/// still delivered as raw items, only their argument events lose the
/// `call_id` resolution.
pub const MAX_TRACKED_CALLS: usize = 256;

/// Event names the mapper handles. An `event:` line that names one of these
/// must carry a JSON payload; any other name passes through as
/// [`TransportEvent::Other`] even when its payload is not JSON.
pub const MAPPED_EVENTS: &[&str] = &[
    "response.output_text.delta",
    "response.output_item.added",
    "response.output_item.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_text.delta",
    "response.completed",
    "response.failed",
    "response.incomplete",
    "error",
];

const MAX_MESSAGE_CHARS: usize = 300;

/// What the mapper made of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapStatus {
    /// One or more events were pushed; the stream continues.
    Event,
    /// A terminal event was pushed: the stream is over.
    Terminal,
    /// The `[DONE]` sentinel.
    Done,
    /// The frame is a known event with an unusable payload. The pump ends
    /// the stream with `Failed`.
    Invalid(&'static str),
}

#[derive(Debug, Default)]
struct CallState {
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    done_emitted: bool,
}

/// Stateful Responses event mapper. One mapper per response.
#[derive(Debug, Default)]
pub struct ResponseMapper {
    /// Calls by key: `call:{call_id}`, or `item:{id}` / `idx:{n}` for an
    /// item that carries no `call_id`.
    states: HashMap<String, CallState>,
    /// Item id to call key.
    by_item: HashMap<String, String>,
    /// Output index to the call keys that carry it. Auxiliary only.
    by_index: HashMap<u64, Vec<String>>,
    counts: BTreeMap<String, u64>,
    suppressed: u64,
    unresolved: u64,
}

impl ResponseMapper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of frames seen per resolved event name. `[DONE]` is counted
    /// under `[DONE]`, a payload that is not JSON under `invalid`.
    pub fn counts(&self) -> &BTreeMap<String, u64> {
        &self.counts
    }

    /// Completion events dropped because the call was already reported.
    pub fn suppressed(&self) -> u64 {
        self.suppressed
    }

    /// `function_call_arguments.*` events that could not be tied to a
    /// `call_id` and were delivered as [`TransportEvent::Other`].
    pub fn unresolved(&self) -> u64 {
        self.unresolved
    }

    /// Maps one frame, pushing zero or more events onto `out`.
    pub fn map(&mut self, frame: &SseFrame, out: &mut Vec<TransportEvent>) -> MapStatus {
        if frame.data.trim() == "[DONE]" {
            self.bump("[DONE]");
            return MapStatus::Done;
        }
        let data = match serde_json::from_str::<Value>(&frame.data) {
            Ok(data) => data,
            Err(_) => {
                // A named, unknown event with a non-JSON payload is still
                // just an event this transport does not know.
                if frame.event == "message" || MAPPED_EVENTS.contains(&frame.event.as_str()) {
                    self.bump("invalid");
                    return MapStatus::Invalid("payload is not JSON");
                }
                self.bump(&frame.event);
                out.push(TransportEvent::Other {
                    event: frame.event.clone(),
                    data: Value::String(frame.data.clone()),
                });
                return MapStatus::Event;
            }
        };
        let event_name = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(frame.event.as_str());
        self.bump(event_name);
        match event_name {
            "response.output_text.delta" => match string_field(&data, "delta") {
                Some(delta) => {
                    out.push(TransportEvent::TextDelta(delta));
                    MapStatus::Event
                }
                None => MapStatus::Invalid("output_text.delta without a string delta"),
            },
            "response.output_item.added" => match data.get("item") {
                Some(item) => {
                    self.track(&data, item, false);
                    out.push(TransportEvent::ItemAdded(item.clone()));
                    MapStatus::Event
                }
                None => MapStatus::Invalid("output_item.added without item"),
            },
            "response.output_item.done" => match data.get("item") {
                Some(item) => {
                    out.push(TransportEvent::ItemDone(item.clone()));
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        match self.track(&data, item, true) {
                            Some(state) if state.done_emitted => {
                                self.suppressed += 1;
                            }
                            state => {
                                // The host executes only on `FunctionArgsDone`.
                                // A call this transport cannot report is a
                                // protocol failure, not a gap to wait on.
                                match (
                                    non_empty(item, "call_id"),
                                    non_empty(item, "name"),
                                    string_field(item, "arguments"),
                                ) {
                                    (Some(call_id), Some(name), Some(arguments)) => {
                                        if let Some(state) = state {
                                            state.done_emitted = true;
                                        }
                                        out.push(TransportEvent::FunctionArgsDone {
                                            call_id,
                                            name,
                                            arguments,
                                        });
                                    }
                                    (_, _, None) => {
                                        return MapStatus::Invalid(
                                            "output_item.done: function_call arguments is not a string",
                                        );
                                    }
                                    (None, _, _) => {
                                        return MapStatus::Invalid(
                                            "output_item.done: function_call item has no call_id",
                                        );
                                    }
                                    (_, None, _) => {
                                        return MapStatus::Invalid(
                                            "output_item.done: function_call item has no name",
                                        );
                                    }
                                }
                            }
                        }
                    }
                    MapStatus::Event
                }
                None => MapStatus::Invalid("output_item.done without item"),
            },
            "response.function_call_arguments.delta" => {
                let Some(delta) = string_field(&data, "delta") else {
                    return MapStatus::Invalid(
                        "function_call_arguments.delta without a string delta",
                    );
                };
                match self.call_id(&data) {
                    Some(call_id) => {
                        out.push(TransportEvent::FunctionArgsDelta { call_id, delta });
                    }
                    None => {
                        self.unresolved += 1;
                        let event = event_name.to_owned();
                        out.push(TransportEvent::Other { event, data });
                    }
                }
                MapStatus::Event
            }
            "response.function_call_arguments.done" => {
                enum ArgsDone {
                    Emit {
                        call_id: String,
                        name: String,
                        arguments: String,
                    },
                    Suppressed,
                    Incomplete,
                }
                let outcome = match self.resolve_state(&data) {
                    Some(state) => {
                        let direct_args = data.get("arguments").and_then(Value::as_str);
                        match (&state.call_id, &state.name) {
                            (Some(call_id), Some(name))
                                if direct_args.is_some() || state.arguments.is_some() =>
                            {
                                if state.done_emitted {
                                    ArgsDone::Suppressed
                                } else if let Some(arguments) = direct_args
                                    .map(str::to_owned)
                                    .or_else(|| state.arguments.clone())
                                {
                                    state.done_emitted = true;
                                    ArgsDone::Emit {
                                        call_id: call_id.clone(),
                                        name: name.clone(),
                                        arguments,
                                    }
                                } else {
                                    ArgsDone::Incomplete
                                }
                            }
                            _ => ArgsDone::Incomplete,
                        }
                    }
                    None => ArgsDone::Incomplete,
                };
                match outcome {
                    ArgsDone::Emit {
                        call_id,
                        name,
                        arguments,
                    } => {
                        out.push(TransportEvent::FunctionArgsDone {
                            call_id,
                            name,
                            arguments,
                        });
                    }
                    ArgsDone::Suppressed => self.suppressed += 1,
                    ArgsDone::Incomplete => {
                        // Incomplete: the raw event stays visible and
                        // `output_item.done` reports the call later.
                        self.unresolved += 1;
                        let event = event_name.to_owned();
                        out.push(TransportEvent::Other { event, data });
                    }
                }
                MapStatus::Event
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                match string_field(&data, "delta") {
                    Some(delta) => {
                        out.push(TransportEvent::ReasoningDelta(delta));
                        MapStatus::Event
                    }
                    None => MapStatus::Invalid("reasoning delta without a string delta"),
                }
            }
            "response.completed" => {
                let response = data.get("response");
                let status = response
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str);
                if let Some(status) = status
                    && status != "completed"
                {
                    let error = format!("response.completed carries status {status}");
                    out.push(TransportEvent::Failed { error });
                    return MapStatus::Terminal;
                }
                let usage = response
                    .and_then(|r| r.get("usage"))
                    .filter(|u| !u.is_null())
                    .cloned();
                out.push(TransportEvent::Completed { usage });
                MapStatus::Terminal
            }
            "response.failed" | "response.incomplete" | "error" => {
                out.push(TransportEvent::Failed {
                    error: failure_message(&data, event_name),
                });
                MapStatus::Terminal
            }
            _ => {
                let event = event_name.to_owned();
                out.push(TransportEvent::Other { event, data });
                MapStatus::Event
            }
        }
    }

    fn bump(&mut self, name: &str) {
        if let Some(count) = self.counts.get_mut(name) {
            *count += 1;
        } else {
            self.counts.insert(name.to_owned(), 1);
        }
    }

    fn ensure_state(
        &mut self,
        key: String,
        item_id: Option<&str>,
        index: Option<u64>,
    ) -> Option<&mut CallState> {
        if !self.states.contains_key(&key) {
            if self.states.len() >= MAX_TRACKED_CALLS {
                return None;
            }
            self.states.insert(key.clone(), CallState::default());
        }
        self.link(&key, item_id, index);
        self.states.get_mut(&key)
    }

    /// Records a `function_call` item under its `call_id`, falling back to
    /// its item id or output index when it has none. Returns its mutable state.
    fn track(&mut self, data: &Value, item: &Value, complete: bool) -> Option<&mut CallState> {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return None;
        }
        let call_id = non_empty_str(item, "call_id");
        let item_id = non_empty_str(item, "id").or_else(|| non_empty_str(data, "item_id"));
        let index = data.get("output_index").and_then(Value::as_u64);
        let key = match (call_id, item_id, index) {
            (Some(call_id), _, _) => format!("call:{call_id}"),
            (None, Some(item_id), _) => self
                .by_item
                .get(item_id)
                .cloned()
                .unwrap_or_else(|| format!("item:{item_id}")),
            (None, None, Some(index)) => format!("idx:{index}"),
            (None, None, None) => return None,
        };
        let state = self.ensure_state(key, item_id, index)?;
        if let Some(call_id) = call_id
            && state.call_id.as_deref() != Some(call_id)
        {
            state.call_id = Some(call_id.to_owned());
        }
        if let Some(name) = non_empty_str(item, "name")
            && state.name.as_deref() != Some(name)
        {
            state.name = Some(name.to_owned());
        }
        // An added item carries empty arguments; only a done item is complete.
        if complete && let Some(arguments) = string_field(item, "arguments") {
            state.arguments = Some(arguments);
        }
        Some(state)
    }

    fn link(&mut self, key: &str, item_id: Option<&str>, index: Option<u64>) {
        if let Some(item_id) = item_id
            && self.by_item.get(item_id).map(String::as_str) != Some(key)
        {
            self.by_item.insert(item_id.to_owned(), key.to_owned());
        }
        if let Some(index) = index {
            let keys = self.by_index.entry(index).or_default();
            if !keys.iter().any(|known| known == key) {
                keys.push(key.to_owned());
            }
        }
    }

    /// Ties an argument event to a call: by its own `call_id`, else by
    /// `item_id`, else by an `output_index` that names exactly one call.
    fn resolve_state(&mut self, data: &Value) -> Option<&mut CallState> {
        let item_id = non_empty_str(data, "item_id");
        let index = data.get("output_index").and_then(Value::as_u64);
        let direct = non_empty_str(data, "call_id");
        let state = if let Some(call_id) = direct {
            let key = format!("call:{call_id}");
            self.ensure_state(key, item_id, index)?
        } else if let Some(key) = item_id.and_then(|id| self.by_item.get(id)) {
            self.states.get_mut(key)?
        } else {
            let key = match self.by_index.get(&index?) {
                Some(keys) if keys.len() == 1 => &keys[0],
                _ => return None,
            };
            self.states.get_mut(key)?
        };
        if let Some(call_id) = direct
            && state.call_id.as_deref() != Some(call_id)
        {
            state.call_id = Some(call_id.to_owned());
        }
        // The item's name wins; an event may only fill a gap.
        if state.name.is_none()
            && let Some(name) = non_empty_str(data, "name")
        {
            state.name = Some(name.to_owned());
        }
        Some(state)
    }

    fn call_id(&mut self, data: &Value) -> Option<String> {
        self.resolve_state(data)?.call_id.clone()
    }
}

fn string_field(data: &Value, key: &str) -> Option<String> {
    data.get(key)?.as_str().map(str::to_owned)
}

fn non_empty_str<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn non_empty(data: &Value, key: &str) -> Option<String> {
    non_empty_str(data, key).map(str::to_owned)
}

/// Best available explanation of a failure event, shortened for transport.
fn failure_message(data: &Value, fallback: &str) -> String {
    let response = data.get("response");
    let error = response.and_then(|r| r.get("error"));
    let candidates = [
        error.and_then(|e| e.get("message")),
        data.get("message"),
        error.and_then(|e| e.get("code")),
        data.get("code"),
        response
            .and_then(|r| r.get("incomplete_details"))
            .and_then(|d| d.get("reason")),
        response.and_then(|r| r.get("status")),
    ];
    let text = candidates
        .into_iter()
        .flatten()
        .find_map(Value::as_str);
    match text {
        Some(detail) if !fallback.is_empty() && detail != fallback => {
            sanitize(&format!("{fallback}: {detail}"), MAX_MESSAGE_CHARS)
        }
        Some(detail) => sanitize(detail, MAX_MESSAGE_CHARS),
        None => sanitize(fallback, MAX_MESSAGE_CHARS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_added_without_call_id_preserves_existing_item_call_binding() {
        let mut mapper = ResponseMapper::new();
        let mut out = Vec::new();
        for data in [
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_keep","call_id":"call_42","delta":"{"}"#,
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_keep","name":"tg"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_keep","delta":"}"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_keep","arguments":"{}"}"#,
        ] {
            let frame = SseFrame {
                event: "message".to_owned(),
                data: data.to_owned(),
                id: None,
            };
            assert_eq!(mapper.map(&frame, &mut out), MapStatus::Event);
        }
        assert_eq!(mapper.unresolved(), 0);
        assert_eq!(
            out[2],
            TransportEvent::FunctionArgsDelta {
                call_id: "call_42".to_owned(),
                delta: "}".to_owned(),
            }
        );
        assert_eq!(
            out[3],
            TransportEvent::FunctionArgsDone {
                call_id: "call_42".to_owned(),
                name: "tg".to_owned(),
                arguments: "{}".to_owned(),
            }
        );
    }

    #[test]
    fn failure_message_preserves_sse_terminal_event_kind() {
        let mut mapper = ResponseMapper::new();
        let mut out = Vec::new();
        for (event, data, expected) in [
            (
                "response.incomplete",
                r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"length"}}}"#,
                "response.incomplete: length",
            ),
            (
                "response.failed",
                r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"overloaded"}}}"#,
                "response.failed: overloaded",
            ),
            (
                "error",
                r#"{"type":"error","code":"rate_limit","message":"slow down"}"#,
                "error: slow down",
            ),
            (
                "response.incomplete",
                r#"{"type":"response.incomplete","response":{}}"#,
                "response.incomplete",
            ),
        ] {
            out.clear();
            let frame = SseFrame {
                event: event.to_owned(),
                data: data.to_owned(),
                id: None,
            };
            assert_eq!(mapper.map(&frame, &mut out), MapStatus::Terminal);
            assert_eq!(
                out,
                vec![TransportEvent::Failed {
                    error: expected.to_owned(),
                }]
            );
        }
    }
}
