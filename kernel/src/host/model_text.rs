//! Optional, round-local plain-text replies for host applications.

use super::llm::{MAX_OUTPUT_TEXT, ModelRound};
use super::round::RoundId;
use crate::{Handle, inference::Protocol, prompt::CachePoint};
use serde_json::Value;
use std::sync::mpsc::{Receiver, SyncSender};

pub(super) type Sender = SyncSender<Result<String, ModelTextError>>;

// ItemAdded is transient. Preserve just the message boundary for a subscriber
// so that equal text from two distinct messages can never look like a mirror.
#[derive(Debug)]
enum Opening {
    None,
    Message(Option<String>),
    Conflict,
}

#[derive(Debug)]
pub(super) struct Pending {
    sender: Sender,
    opening: Opening,
}

impl Pending {
    pub(super) fn new(sender: Sender) -> Box<Self> {
        Box::new(Self {
            sender,
            opening: Opening::None,
        })
    }

    pub(super) fn added(&mut self, value: &Value, has_output: bool) {
        let item = value.get("item").filter(|i| i.is_object()).unwrap_or(value);
        if item["type"] != "message" {
            return;
        }
        self.opening = if has_output || !matches!(self.opening, Opening::None) {
            Opening::Conflict
        } else {
            match item.get("id") {
                None => Opening::Message(None),
                Some(Value::String(id)) if !id.is_empty() && id.len() <= MAX_OUTPUT_TEXT => {
                    Opening::Message(Some(id.clone()))
                }
                _ => Opening::Conflict,
            }
        };
    }

    pub(super) fn publish(self, round: &ModelRound, branch: Option<&CachePoint>, count: usize) {
        let answer = committed(round, branch, count, self.opening);
        let _ = self.sender.try_send(answer);
    }
}

/// A single direct model round from [`super::Host::deliver_with_model_text`].
/// Poll with `result.try_recv()` while driving the host. Disconnection before
/// a result means no confirmed commit (for example, an abort or dropped host).
/// Dropping this receiver does not cancel work or change the archive.
#[derive(Debug)]
pub struct ModelTextReceipt {
    pub source: Handle,
    pub round: RoundId,
    /// A committed answer is still untrusted model output. Validate its
    /// application schema before using it. This channel carries no authority.
    pub result: Receiver<Result<String, ModelTextError>>,
}

/// Why a committed model round did not yield one complete plain-text answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTextError {
    /// The host committed the round without a history branch.
    NoBranch,
    /// There was no non-blank answer in this round.
    NoText,
    /// A message was incomplete or exceeded the streamed text budget.
    Incomplete,
    /// The protocol or output contained something other than plain text.
    NotPlainText,
    /// Several answers or inconsistent streamed and completed messages.
    Ambiguous,
}

fn committed(
    round: &ModelRound,
    branch: Option<&CachePoint>,
    output_count: usize,
    opening: Opening,
) -> Result<String, ModelTextError> {
    use ModelTextError::*;
    let point = branch.ok_or(NoBranch)?;
    if round.protocol != Protocol::Functions || round.next_effect_id != 0 {
        return Err(NotPlainText);
    }
    if round.stream_text.truncated() {
        return Err(Incomplete);
    }
    if matches!(opening, Opening::Conflict) {
        return Err(Ambiguous);
    }
    // Only this round's outputs. Even the materialized input suffix lives
    // outside this slice, regardless of its role or the current follow head.
    let start = point
        .delta
        .len()
        .checked_sub(output_count)
        .ok_or(Incomplete)?;
    let mut streamed = None;
    let mut completed = None;
    for item in &point.delta[start..] {
        let slot = match item.get("type") {
            None if completed.is_some() => return Err(Ambiguous),
            None => &mut streamed,
            Some(kind) if kind == "message" => {
                if let Opening::Message(Some(id)) = &opening
                    && item["id"].as_str() != Some(id.as_str())
                {
                    return Err(Ambiguous);
                }
                &mut completed
            }
            _ => return Err(NotPlainText),
        };
        if slot.is_some() {
            return Err(Ambiguous);
        }
        if item["role"] != "assistant" || !item["refusal"].is_null() {
            return Err(NotPlainText);
        }
        if item.get("status").is_some_and(|s| s != "completed") {
            return Err(Incomplete);
        }
        *slot = Some(content(&item["content"])?);
    }
    if matches!(opening, Opening::Message(_)) && completed.is_none() {
        return Err(Incomplete);
    }
    // A provider may mirror the deltas in one subsequent output_item.done.
    match (streamed, completed) {
        (Some(a), Some(b)) if a != b => Err(Ambiguous),
        (Some(answer), _) | (_, Some(answer)) if !answer.trim().is_empty() => Ok(answer),
        _ => Err(NoText),
    }
}

fn content(value: &Value) -> Result<String, ModelTextError> {
    use ModelTextError::*;
    let mut answer = String::new();
    let mut append = |s: &str| {
        if s.len() > MAX_OUTPUT_TEXT - answer.len() {
            return Err(Incomplete);
        }
        answer.push_str(s);
        Ok(())
    };
    match value {
        Value::String(s) => append(s)?,
        Value::Array(parts) => {
            for p in parts {
                if !matches!(p["type"].as_str(), Some("output_text" | "text")) {
                    return Err(NotPlainText);
                }
                append(p["text"].as_str().ok_or(NotPlainText)?)?;
            }
        }
        _ => return Err(NotPlainText),
    }
    Ok(answer)
}
