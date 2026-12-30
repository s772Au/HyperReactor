//! Scripted model transport for end-to-end tests, plus the offline replay of
//! archived benchmark records. No socket is ever opened here.
//!
//! A script is a sequence of [`Step`]s. Each request plays the next script on
//! its own producer thread and records the request it was given. A request
//! that arrives after the last script fails with a `Failed` event, so a test
//! that fires more rounds than it scripted notices.

use super::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::Receiver,
    },
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(5);
const STALL_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Delivers one event.
    Event(TransportEvent),
    /// Waits before the next step; a cancel cuts the wait short.
    Wait(Duration),
    /// Produces nothing until the request is cancelled. A block that is
    /// never cancelled ends the stream after ten seconds.
    Block,
}

/// Transport that answers from scripts.
#[derive(Clone, Default)]
pub struct ScriptedTransport {
    scripts: Arc<Mutex<VecDeque<Arc<[Step]>>>>,
    repeat: Option<Arc<[Step]>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ScriptedTransport {
    /// One script per request, played in order.
    pub fn new(scripts: Vec<Vec<Step>>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into_iter().map(Arc::from).collect())),
            repeat: None,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// One script for one request.
    pub fn once(steps: Vec<Step>) -> Self {
        Self::new(vec![steps])
    }

    /// One script for every request.
    pub fn repeating(steps: Vec<Step>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(VecDeque::new())),
            repeat: Some(Arc::from(steps)),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Every request the transport was given, in order.
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Scripts not yet played.
    pub fn pending(&self) -> usize {
        self.scripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl ModelTransport for ScriptedTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(req);
        let script = self
            .scripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .or_else(|| self.repeat.clone());
        thread::spawn(move || play(script, cancel, sink));
    }

    fn sends_tools(&self, _provider: &str, _model: &str) -> Option<bool> {
        // The test double records the ModelRequest as given; no wire filtering.
        Some(true)
    }
}

fn play(script: Option<Arc<[Step]>>, cancel: CancelToken, sink: EventSink) {
    let Some(script) = script else {
        let _ = sink.send(TransportEvent::Failed {
            error: "scripted transport has no script left".into(),
        });
        cancel.acknowledge();
        return;
    };
    for step in script.iter() {
        match step {
            Step::Event(event) => {
                if cancel.is_cancelled() {
                    break;
                }
                if !sink.send(event.clone()) {
                    cancel.acknowledge();
                    return;
                }
                if event.is_terminal() {
                    // A stream ends at its terminal event: a cancellation
                    // arriving with it must not append a second terminal.
                    cancel.acknowledge();
                    return;
                }
            }
            Step::Wait(duration) => {
                if !wait(&cancel, *duration) {
                    break;
                }
            }
            Step::Block => {
                if wait(&cancel, STALL_LIMIT) {
                    let _ = sink.send(TransportEvent::Failed {
                        error: "scripted stream stalled".into(),
                    });
                    cancel.acknowledge();
                    return;
                }
                break;
            }
        }
    }
    if cancel.is_cancelled() {
        let _ = sink.send(TransportEvent::Cancelled);
    }
    cancel.acknowledge();
}

/// Waits up to `limit`. Returns `true` when the time ran out and `false`
/// when the request was cancelled first.
fn wait(cancel: &CancelToken, limit: Duration) -> bool {
    let deadline = Instant::now()
        .checked_add(limit)
        .unwrap_or_else(|| Instant::now() + STALL_LIMIT);
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(POLL));
    }
}

/// Blocks until the stream closes and returns every event it delivered.
pub fn collect(rx: Receiver<TransportEvent>) -> Vec<TransportEvent> {
    rx.into_iter().collect()
}

/// Rebuilds the SSE stream of one archived benchmark record.
///
/// The archive (`kernel/benchmarks/*.jsonl`) keeps one summary line per trial:
/// the text of every `response.output_text.delta` with its arrival time, the
/// arrival time of `response.completed` and the token usage. It does not keep
/// raw frames. The rebuilt stream therefore carries exactly the recorded
/// fields — the deltas in order and one completion with the recorded usage —
/// and nothing the archive does not prove. Every other event type, the
/// `[DONE]` sentinel included, is absent because the archive has no evidence
/// of it.
pub fn archive_record_to_sse(record: &Value) -> Result<String, String> {
    let deltas = record
        .get("deltas")
        .and_then(Value::as_array)
        .ok_or("record has no deltas array")?;
    let input_tokens = record
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or("record has no input_tokens")?;
    let output_tokens = record
        .get("output_tokens")
        .and_then(Value::as_u64)
        .ok_or("record has no output_tokens")?;
    record
        .get("done_us")
        .and_then(Value::as_u64)
        .ok_or("record has no done_us")?;
    let mut stream = String::new();
    for (index, delta) in deltas.iter().enumerate() {
        let pair = delta
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| format!("delta {index} is not a [time, text] pair"))?;
        let text = pair[1]
            .as_str()
            .ok_or_else(|| format!("delta {index} has no text"))?;
        let event = json!({
            "type": "response.output_text.delta",
            "sequence_number": index,
            "output_index": 0,
            "delta": text,
        });
        stream.push_str(&format!(
            "event: response.output_text.delta\ndata: {event}\n\n"
        ));
    }
    let completed = json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens},
        },
    });
    stream.push_str(&format!("event: response.completed\ndata: {completed}\n\n"));
    Ok(stream)
}
