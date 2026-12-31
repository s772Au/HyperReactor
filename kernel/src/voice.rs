//! P03/G-08: trusted local voice indications and their bounded control-plane state.
//!
//! This module is pure: no clock, no I/O and no host. A trusted local gate or
//! embedder constructs a VoiceIndication through VoiceGate. The fields of
//! VoiceIndication are private and it is not deserializable, so a model reply,
//! a page script or a signal payload cannot turn into VoiceKind::Stop by
//! supplying JSON. Only compiled-in trusted local code can call VoiceGate.
//!
//! Query transcripts are opaque, size-bounded data. They never carry a right,
//! never become an instruction to the host and are not stored in events or on
//! disk.

use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

pub const VOICE_STOP_REASON: &str = "voice_stop";
pub const DEFAULT_CHANNEL: &str = "voice";
pub const DEFAULT_MAX_PENDING: usize = 8;
pub const DEFAULT_MAX_UTTERANCE_BYTES: usize = 8192;
/// Largest transcript the local gate accepts at all. The host config limit is
/// usually much smaller and truncates deterministically.
pub const MAX_UTTERANCE_BYTES_HARD: usize = 1_048_576;
pub const MAX_PENDING_HARD: usize = 1024;
pub const MAX_SUPERSEDES: usize = 64;
pub const MAX_STOP_REASON_BYTES: usize = 256;
pub const MAX_VOICE_CHANNEL_BYTES: usize = 128;

/// Host configuration for the local voice control plane. Disabled by default:
/// disabled voice never emits voice events, never starts a model round and a
/// Stop indication does not estopped the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceConfig {
    pub enabled: bool,
    pub channel: String,
    pub max_pending: usize,
    pub max_utterance_bytes: usize,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            channel: DEFAULT_CHANNEL.to_owned(),
            max_pending: DEFAULT_MAX_PENDING,
            max_utterance_bytes: DEFAULT_MAX_UTTERANCE_BYTES,
        }
    }
}

/// Checked construction and ordering by the trusted local voice front end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceError {
    InvalidSequence,
    SequenceReplay,
    InvalidUtterance,
    MissingText,
    EmptyTranscript,
    EmptyAfterLimit,
    TranscriptTooLarge,
    InvalidConfidence,
    EmptySupersedes,
    TooManySupersedes,
    StopReasonTooLong,
    QueueFull,
    UtteranceFinalized,
}

impl VoiceError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidSequence => "invalid_sequence",
            Self::SequenceReplay => "sequence_replay",
            Self::InvalidUtterance => "invalid_utterance",
            Self::MissingText => "missing_transcript",
            Self::EmptyTranscript => "empty_transcript",
            Self::EmptyAfterLimit => "empty_after_limit",
            Self::TranscriptTooLarge => "transcript_too_large",
            Self::InvalidConfidence => "invalid_confidence",
            Self::EmptySupersedes => "empty_supersedes",
            Self::TooManySupersedes => "too_many_supersedes",
            Self::StopReasonTooLong => "stop_reason_too_long",
            Self::QueueFull => "queue_full",
            Self::UtteranceFinalized => "utterance_finalized",
        }
    }
}

impl std::fmt::Display for VoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceKind {
    Query,
    Redirect { supersedes: Vec<u64> },
    Stop { reason: Option<String> },
}

/// One trusted local indication. Fields are private: only VoiceGate methods
/// can build a value; there is no Deserialize or From<Value> implementation.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceIndication {
    seq: u64,
    utterance_id: u64,
    exact_queue_bounds: bool,
    kind: VoiceKind,
    text: Option<String>,
    confidence: Option<f64>,
    at_us: u64,
    /// Trusted-local explicit "this is the final revision of this utterance"
    /// marker. Only `VoiceGate::query_final` sets it; non-Query kinds are never final.
    final_: bool,
    /// Optional absolute host-monotonic validity deadline. `None` is the
    /// original no-TTL behavior for every existing caller.
    valid_until_us: Option<u64>,
}

impl VoiceIndication {
    /// Request the stored UTF-8 lengths and truncation flag even if this
    /// Query queues behind an earlier utterance. The default in that case
    /// is the legacy zero tuple. No impact on admission or the model input.
    #[must_use]
    pub fn with_exact_queue_bounds(mut self) -> Self {
        self.exact_queue_bounds = matches!(self.kind, VoiceKind::Query);
        self
    }

    pub(crate) fn exact_queue_bounds(&self) -> bool { self.exact_queue_bounds }

    pub fn seq(&self) -> u64 { self.seq }
    pub fn utterance_id(&self) -> u64 { self.utterance_id }
    pub fn kind(&self) -> &VoiceKind { &self.kind }
    pub fn text(&self) -> Option<&str> { self.text.as_deref() }
    pub fn confidence(&self) -> Option<f64> { self.confidence }
    pub fn at_us(&self) -> u64 { self.at_us }
    /// True only for a Query built by `VoiceGate::query_final`. The Host uses
    /// this marker to close one pending utterance; it is data about the local
    /// speech front end's final revision, never a permission or model instruction.
    pub fn is_final(&self) -> bool { self.final_ }
    /// Optional half-open validity deadline in host-monotonic microseconds:
    /// the indication is live while `now < valid_until_us` and stale at
    /// `now >= valid_until_us`. `None` keeps the original no-TTL behavior.
    pub fn valid_until_us(&self) -> Option<u64> { self.valid_until_us }

    /// Attach an optional validity deadline to an already trusted gate value.
    /// This adds data only; it cannot grant a right or manufacture a kind.
    pub fn with_valid_until_us(mut self, valid_until_us: u64) -> Self {
        self.valid_until_us = Some(valid_until_us);
        self
    }
}

/// Capability object for the trusted local gate/embedder. There is no wire
/// parser here. Construct it only in the trusted local speech front end; no
/// model message, page event or signal calls this API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceGate {
    _private: (),
}

impl VoiceGate {
    pub fn local() -> Self { Self { _private: () } }
    pub fn new() -> Self { Self::local() }

    fn base(seq: u64, utterance_id: u64) -> Result<(), VoiceError> {
        if seq == 0 { return Err(VoiceError::InvalidSequence); }
        if utterance_id == 0 { return Err(VoiceError::InvalidUtterance); }
        Ok(())
    }

    pub fn query(
        &self,
        seq: u64,
        utterance_id: u64,
        text: impl Into<String>,
        confidence: Option<f64>,
        at_us: u64,
    ) -> Result<VoiceIndication, VoiceError> {
        self.query_with_final(seq, utterance_id, text, confidence, at_us, false)
    }

    /// Trusted-local explicit final revision of one utterance. Same arguments
    /// and validation as `query`, but the returned indication carries the
    /// final marker. When accepted into the pending queue it both replaces the
    /// current pending text/confidence/seq/at_us and closes that utterance;
    /// later revisions of the same id are typed rejected. Immediate
    /// Accepted/Duplicate behavior for non-final Query is unchanged.
    pub fn query_final(
        &self,
        seq: u64,
        utterance_id: u64,
        text: impl Into<String>,
        confidence: Option<f64>,
        at_us: u64,
    ) -> Result<VoiceIndication, VoiceError> {
        self.query_with_final(seq, utterance_id, text, confidence, at_us, true)
    }

    fn query_with_final(
        &self,
        seq: u64,
        utterance_id: u64,
        text: impl Into<String>,
        confidence: Option<f64>,
        at_us: u64,
        final_: bool,
    ) -> Result<VoiceIndication, VoiceError> {
        Self::base(seq, utterance_id)?;
        let text = text.into();
        validate_text(&text)?;
        validate_confidence(confidence)?;
        Ok(VoiceIndication {
            seq,
            utterance_id,
            exact_queue_bounds: false,
            kind: VoiceKind::Query,
            text: Some(text),
            confidence,
            at_us,
            final_,
            valid_until_us: None,
        })
    }

    pub fn redirect(
        &self,
        seq: u64,
        utterance_id: u64,
        supersedes: &[u64],
        at_us: u64,
    ) -> Result<VoiceIndication, VoiceError> {
        Self::base(seq, utterance_id)?;
        if supersedes.is_empty() { return Err(VoiceError::EmptySupersedes); }
        if supersedes.len() > MAX_SUPERSEDES { return Err(VoiceError::TooManySupersedes); }
        Ok(VoiceIndication {
            seq,
            utterance_id,
            exact_queue_bounds: false,
            kind: VoiceKind::Redirect { supersedes: supersedes.to_vec() },
            text: None,
            confidence: None,
            at_us,
            final_: false,
            valid_until_us: None,
        })
    }

    pub fn stop(
        &self,
        seq: u64,
        utterance_id: u64,
        reason: Option<&str>,
        at_us: u64,
    ) -> Result<VoiceIndication, VoiceError> {
        Self::base(seq, utterance_id)?;
        let reason = match reason {
            Some(r) => {
                if r.len() > MAX_STOP_REASON_BYTES { return Err(VoiceError::StopReasonTooLong); }
                if r.is_empty() { None } else { Some(r.to_owned()) }
            }
            None => None,
        };
        Ok(VoiceIndication {
            seq,
            utterance_id,
            exact_queue_bounds: false,
            kind: VoiceKind::Stop { reason },
            text: None,
            confidence: None,
            at_us,
            final_: false,
            valid_until_us: None,
        })
    }
}

fn validate_text(text: &str) -> Result<(), VoiceError> {
    if text.trim().is_empty() { return Err(VoiceError::EmptyTranscript); }
    if text.len() > MAX_UTTERANCE_BYTES_HARD { return Err(VoiceError::TranscriptTooLarge); }
    Ok(())
}

fn validate_confidence(confidence: Option<f64>) -> Result<(), VoiceError> {
    if let Some(value) = confidence
        && (!value.is_finite() || !(0.0..=1.0).contains(&value))
    {
        return Err(VoiceError::InvalidConfidence);
    }
    Ok(())
}

/// Truncate to at most limit bytes without splitting a UTF-8 character. The
/// returned flag says whether bytes were dropped; original_bytes is the raw
/// transcript length before truncation.
pub fn truncate_utterance(text: &str, limit_bytes: usize) -> (String, usize, bool) {
    let original = text.len();
    if original <= limit_bytes {
        return (text.to_owned(), original, false);
    }
    let mut end = limit_bytes.min(original);
    while end > 0 && !text.is_char_boundary(end) { end -= 1; }
    (text[..end].to_owned(), original, true)
}

/// A bounded transcript payload ready for the model request. It is data only:
/// it carries no permission and is never interpreted as an action by the host.
#[derive(Debug, Clone, PartialEq)]
pub struct VoicePayload {
    pub seq: u64,
    pub utterance_id: u64,
    pub text: String,
    pub confidence: Option<f64>,
    pub at_us: u64,
    pub original_bytes: usize,
    pub truncated: bool,
}

impl VoicePayload {
    /// Compact JSON handed to the model as an input_text block. Transcript
    /// characters are JSON-escaped, so the payload remains one data value.
    pub fn to_json(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "voice_query": {
                "utterance_id": self.utterance_id,
                "seq": self.seq,
                "text": self.text,
                "at_us": self.at_us,
                "truncated": self.truncated,
                "original_bytes": self.original_bytes,
            }
        });
        if let Some(confidence) = self.confidence {
            payload["voice_query"]["confidence"] = serde_json::json!(confidence);
        }
        payload
    }

    pub fn input_text(&self) -> String { self.to_json().to_string() }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingVoice {
    pub seq: u64,
    pub utterance_id: u64,
    pub text: String,
    pub confidence: Option<f64>,
    pub at_us: u64,
    pub original_bytes: usize,
    pub truncated: bool,
    /// Optional half-open validity deadline carried from the trusted
    /// indication. `None` means this pending utterance has no TTL.
    pub valid_until_us: Option<u64>,
}

impl PendingVoice {
    pub fn payload(&self) -> VoicePayload {
        VoicePayload {
            seq: self.seq,
            utterance_id: self.utterance_id,
            text: self.text.clone(),
            confidence: self.confidence,
            at_us: self.at_us,
            original_bytes: self.original_bytes,
            truncated: self.truncated,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueryAcceptance {
    New { utterance_id: u64 },
    Updated { utterance_id: u64 },
    Duplicate { utterance_id: u64 },
}

/// Pure bounded utterance queue, partial merge and idempotence state. The host
/// owns one instance; it is never persisted or restored on restart.
#[derive(Debug, Clone)]
pub struct VoiceState {
    max_pending: usize,
    max_utterance_bytes: usize,
    last_seq: Option<u64>,
    pending: VecDeque<PendingVoice>,
    known: HashSet<u64>,
    known_order: VecDeque<u64>,
    /// Utterances explicitly closed by a final marker. This set is a subset
    /// of `known` and is evicted with that bounded history; never persisted.
    finalized: HashSet<u64>,
    known_limit: usize,
}

impl VoiceState {
    pub fn new(max_pending: usize, max_utterance_bytes: usize) -> Self {
        let max_pending = max_pending.clamp(1, MAX_PENDING_HARD);
        let known_limit = max_pending.saturating_mul(8).clamp(32, 4096);
        Self {
            max_pending,
            max_utterance_bytes: max_utterance_bytes.clamp(1, MAX_UTTERANCE_BYTES_HARD),
            last_seq: None,
            pending: VecDeque::new(),
            known: HashSet::new(),
            known_order: VecDeque::new(),
            finalized: HashSet::new(),
            known_limit,
        }
    }

    pub fn max_pending(&self) -> usize { self.max_pending }
    pub fn max_utterance_bytes(&self) -> usize { self.max_utterance_bytes }
    pub fn last_seq(&self) -> Option<u64> { self.last_seq }
    pub fn pending_len(&self) -> usize { self.pending.len() }
    pub fn pending(&self) -> impl Iterator<Item = &PendingVoice> { self.pending.iter() }
    pub fn front_pending(&self) -> Option<&PendingVoice> { self.pending.front() }
    pub(crate) fn back_pending(&self) -> Option<&PendingVoice> { self.pending.back() }
    pub fn pending_of(&self, utterance_id: u64) -> Option<&PendingVoice> {
        self.pending.iter().find(|p| p.utterance_id == utterance_id)
    }
    pub fn is_known(&self, utterance_id: u64) -> bool { self.known.contains(&utterance_id) }
    pub fn is_finalized(&self, utterance_id: u64) -> bool { self.finalized.contains(&utterance_id) }
    /// Record the Host-confirmed closure of a known utterance. Closure is
    /// intentionally deferred for a brand-new final Query until the Host knows
    /// it was Accepted or Queued (a Rejected new final does not close the id).
    pub fn mark_finalized(&mut self, utterance_id: u64) -> bool {
        if self.known.contains(&utterance_id) {
            self.finalized.insert(utterance_id);
            true
        } else {
            false
        }
    }
    pub fn is_pending(&self, utterance_id: u64) -> bool {
        self.pending.iter().any(|p| p.utterance_id == utterance_id)
    }

    /// Every indication consumes a strictly increasing positive sequence
    /// number, including a Stop. A replay or reordering is rejected without
    /// touching pending work or the host state.
    pub fn check_sequence(&mut self, seq: u64) -> Result<(), VoiceError> {
        if seq == 0 { return Err(VoiceError::InvalidSequence); }
        if let Some(last) = self.last_seq
            && seq <= last
        {
            return Err(VoiceError::SequenceReplay);
        }
        self.last_seq = Some(seq);
        Ok(())
    }

    fn remember(&mut self, utterance_id: u64) {
        if self.known.insert(utterance_id) {
            self.known_order.push_back(utterance_id);
        }
        while self.known.len() > self.known_limit {
            let Some(old) = self.known_order.pop_front() else { break; };
            if self.pending.iter().any(|p| p.utterance_id == old) {
                self.known_order.push_back(old);
                // Find an older non-pending entry to evict; bounded pending
                // guarantees one exists once known exceeds its limit.
                let mut evicted = false;
                for _ in 0..self.known_order.len() {
                    if let Some(candidate) = self.known_order.pop_front() {
                        if self.pending.iter().any(|p| p.utterance_id == candidate) {
                            self.known_order.push_back(candidate);
                        } else {
                            self.known.remove(&candidate);
                            self.finalized.remove(&candidate);
                            evicted = true;
                            break;
                        }
                    }
                }
                if !evicted { break; }
            } else {
                self.known.remove(&old);
                self.finalized.remove(&old);
            }
        }
    }

    /// Submit a non-final Query/partial revision. Sequence must already be
    /// consumed via check_sequence. Revisions of a still-pending utterance
    /// replace the text and are reported as Updated (no second trigger);
    /// revisions arriving after dispatch or supersession are Duplicate and
    /// have no effect; a finalized id is typedly rejected before any mutation.
    pub fn submit_query(
        &mut self,
        seq: u64,
        utterance_id: u64,
        text: Option<&str>,
        confidence: Option<f64>,
        at_us: u64,
    ) -> Result<QueryAcceptance, VoiceError> {
        self.submit_query_with_validity(seq, utterance_id, text, confidence, at_us, None)
    }

    /// Same as `submit_query`, plus an optional absolute validity deadline
    /// stored on the pending utterance. A revision replaces the stored
    /// deadline: `None` clears it and `Some` refreshes it (as in the prototype
    /// mirror). Additive, so existing callers keep the no-TTL default.
    pub fn submit_query_with_validity(
        &mut self,
        seq: u64,
        utterance_id: u64,
        text: Option<&str>,
        confidence: Option<f64>,
        at_us: u64,
        valid_until_us: Option<u64>,
    ) -> Result<QueryAcceptance, VoiceError> {
        self.submit_query_with_final(seq, utterance_id, text, confidence, at_us, false, valid_until_us)
    }

    /// Submit a trusted-local explicit-final revision. For an existing pending
    /// utterance this validates/updates the pending fields and closes the id
    /// (late revisions then fail with UtteranceFinalized). For a known
    /// non-pending id it is an ordinary Duplicate and never retroactively
    /// finalizes it. For a brand-new id it creates the pending utterance; the
    /// Host calls mark_finalized only after Accepted/Queued (a rejected new
    /// final does not close the id). Returns Updated for pending closure; the
    /// Host maps that final update to VoiceAckKind::Finalized.
    pub fn submit_query_final(
        &mut self,
        seq: u64,
        utterance_id: u64,
        text: Option<&str>,
        confidence: Option<f64>,
        at_us: u64,
    ) -> Result<QueryAcceptance, VoiceError> {
        self.submit_query_final_with_validity(seq, utterance_id, text, confidence, at_us, None)
    }

    /// Same as `submit_query_final`, plus optional half-open validity metadata
    /// stored on (or refreshing) the pending utterance.
    pub fn submit_query_final_with_validity(
        &mut self,
        seq: u64,
        utterance_id: u64,
        text: Option<&str>,
        confidence: Option<f64>,
        at_us: u64,
        valid_until_us: Option<u64>,
    ) -> Result<QueryAcceptance, VoiceError> {
        self.submit_query_with_final(seq, utterance_id, text, confidence, at_us, true, valid_until_us)
    }

    fn submit_query_with_final(
        &mut self,
        seq: u64,
        utterance_id: u64,
        text: Option<&str>,
        confidence: Option<f64>,
        at_us: u64,
        is_final: bool,
        valid_until_us: Option<u64>,
    ) -> Result<QueryAcceptance, VoiceError> {
        if utterance_id == 0 { return Err(VoiceError::InvalidUtterance); }
        // Final closure wins over pending/known handling: a late revision may
        // not mutate the closed pending utterance or turn dispatch into revival.
        if self.finalized.contains(&utterance_id) { return Err(VoiceError::UtteranceFinalized); }
        if let Some(index) = self.pending.iter().position(|p| p.utterance_id == utterance_id) {
            if let Some(text) = text {
                validate_text(text)?;
                let (bounded, original_bytes, truncated) = truncate_utterance(text, self.max_utterance_bytes);
                if bounded.is_empty() { return Err(VoiceError::EmptyAfterLimit); }
                validate_confidence(confidence)?;
                let pending = &mut self.pending[index];
                pending.text = bounded;
                pending.original_bytes = original_bytes;
                pending.truncated = truncated;
                pending.at_us = at_us;
                pending.seq = seq;
                if confidence.is_some() { pending.confidence = confidence; }
            } else if let Some(value) = confidence {
                validate_confidence(Some(value))?;
                self.pending[index].confidence = Some(value);
                self.pending[index].at_us = at_us;
                self.pending[index].seq = seq;
            } else {
                self.pending[index].at_us = at_us;
                self.pending[index].seq = seq;
            }
            self.pending[index].valid_until_us = valid_until_us;
            if is_final { self.finalized.insert(utterance_id); }
            return Ok(QueryAcceptance::Updated { utterance_id });
        }
        if self.known.contains(&utterance_id) {
            return Ok(QueryAcceptance::Duplicate { utterance_id });
        }
        let Some(text) = text else { return Err(VoiceError::MissingText); };
        validate_text(text)?;
        validate_confidence(confidence)?;
        if self.pending.len() >= self.max_pending { return Err(VoiceError::QueueFull); }
        let (bounded, original_bytes, truncated) = truncate_utterance(text, self.max_utterance_bytes);
        if bounded.is_empty() { return Err(VoiceError::EmptyAfterLimit); }
        let id = utterance_id;
        self.pending.push_back(PendingVoice {
            seq,
            utterance_id,
            text: bounded,
            confidence,
            at_us,
            original_bytes,
            truncated,
            valid_until_us,
        });
        self.remember(id);
        Ok(QueryAcceptance::New { utterance_id })
    }

    /// Remove pending utterances whose optional half-open validity has closed
    /// at `now` (`now >= valid_until_us`). `None` entries never expire.
    /// Removed entries are returned in queue order; `known`/`finalized` stay so
    /// an expired utterance cannot be revived by a later partial and its late
    /// revisions keep their normal typed outcomes. No sequence is consumed.
    pub fn expire_pending(&mut self, now: u64) -> Vec<PendingVoice> {
        self.expire_pending_keeping(now, None)
    }

    /// Same closed-deadline sweep, but keeps one pending utterance (the
    /// target of a fresh revision that is about to refresh its own deadline).
    /// Used by the Host before recipient sync so expired entries still get
    /// their own `stale_event` accounting while a fresh update can survive.
    pub(crate) fn expire_pending_keeping(&mut self, now: u64, keep_utterance_id: Option<u64>) -> Vec<PendingVoice> {
        let mut expired = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            let closed = self.pending[index]
                .valid_until_us
                .is_some_and(|valid_until_us| now >= valid_until_us);
            if closed && keep_utterance_id != Some(self.pending[index].utterance_id) {
                if let Some(pending) = self.pending.remove(index) {
                    expired.push(pending);
                }
            } else {
                index += 1;
            }
        }
        expired
    }

    /// Earliest optional validity deadline among pending utterances. The Host
    /// offers this as a wake so expiry is observed even when a quota retry is
    /// later.
    pub fn next_valid_until_us(&self) -> Option<u64> {
        self.pending.iter().filter_map(|pending| pending.valid_until_us).min()
    }

    pub fn take_pending(&mut self, utterance_id: u64) -> Option<PendingVoice> {
        let index = self.pending.iter().position(|p| p.utterance_id == utterance_id)?;
        self.pending.remove(index)
    }

    /// Withdraw pending (not yet admitted) utterances. Returns removed ids in
    /// input order; duplicate ids are removed once. Known ids stay known so a
    /// late partial cannot start them again.
    pub fn supersede_pending(&mut self, ids: &[u64]) -> Vec<u64> {
        if self.pending.is_empty() || ids.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            if ids[..i].contains(&id) {
                continue;
            }
            if let Some(index) = self.pending.iter().position(|p| p.utterance_id == id) {
                self.pending.remove(index);
                removed.push(id);
            }
        }
        removed
    }

    pub fn clear_pending(&mut self) -> Vec<u64> {
        let ids = self.pending.drain(..).map(|p| p.utterance_id).collect();
        ids
    }
}

/// Result of Host::voice_indication and its acknowledgements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAckKind {
    Accepted,
    Queued,
    Updated,
    /// A final Query revision updated and closed an existing pending utterance.
    /// Late same-id revisions are then Rejected("utterance_finalized").
    Finalized,
    Duplicate,
    Redirected,
    Stopped,
    AlreadyStopped,
    Rejected,
}

/// Per-call acknowledgement. It never contains the transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceAck {
    pub seq: u64,
    pub utterance_id: u64,
    pub kind: VoiceAckKind,
    pub reason: Option<String>,
    pub round: Option<u64>,
    pub queue_len: usize,
    pub text_bytes: Option<usize>,
    pub original_bytes: Option<usize>,
    pub truncated: bool,
    pub superseded: Vec<u64>,
    pub ignored: Vec<u64>,
}

impl VoiceAck {
    pub fn new(seq: u64, utterance_id: u64, kind: VoiceAckKind) -> Self {
        Self {
            seq,
            utterance_id,
            kind,
            reason: None,
            round: None,
            queue_len: 0,
            text_bytes: None,
            original_bytes: None,
            truncated: false,
            superseded: Vec::new(),
            ignored: Vec::new(),
        }
    }
    pub fn accepted(&self) -> bool {
        !matches!(self.kind, VoiceAckKind::Rejected)
    }
    pub fn rejected(reason: impl Into<String>) -> Self {
        // Used by Host with the indication fields filled by the caller.
        let mut ack = Self::new(0, 0, VoiceAckKind::Rejected);
        ack.reason = Some(reason.into());
        ack
    }
    pub fn rejected_for(mut self, reason: impl Into<String>) -> Self {
        self.kind = VoiceAckKind::Rejected;
        self.reason = Some(reason.into());
        self
    }
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_only_builds_bounded_checked_indications() {
        let gate = VoiceGate::local();
        assert_eq!(gate.query(0, 1, "hi", None, 10).unwrap_err(), VoiceError::InvalidSequence);
        assert_eq!(gate.query(1, 0, "hi", None, 10).unwrap_err(), VoiceError::InvalidUtterance);
        assert_eq!(gate.query(1, 1, "  ", None, 10).unwrap_err(), VoiceError::EmptyTranscript);
        assert_eq!(gate.query(1, 1, "hi", Some(f64::NAN), 10).unwrap_err(), VoiceError::InvalidConfidence);
        assert_eq!(gate.query(1, 1, "hi", Some(1.1), 10).unwrap_err(), VoiceError::InvalidConfidence);
        assert_eq!(gate.redirect(1, 1, &[], 10).unwrap_err(), VoiceError::EmptySupersedes);
        assert_eq!(gate.stop(1, 1, Some(&"x".repeat(MAX_STOP_REASON_BYTES + 1)), 10).unwrap_err(), VoiceError::StopReasonTooLong);
        let q = gate.query(1, 7, "hello", Some(0.75), 10).unwrap();
        assert_eq!(q.kind(), &VoiceKind::Query);
        assert_eq!(q.text(), Some("hello"));
        assert!(!q.is_final(), "ordinary query is non-final");
        let qf = gate.query_final(2, 7, "hello final", Some(0.8), 20).unwrap();
        assert_eq!(qf.kind(), &VoiceKind::Query, "final stays the unit Query kind plus private marker");
        assert_eq!(qf.text(), Some("hello final"));
        assert_eq!(qf.confidence(), Some(0.8));
        assert!(qf.is_final());
        assert_eq!(gate.query_final(0, 1, "hi", None, 10).unwrap_err(), VoiceError::InvalidSequence);
        assert_eq!(gate.query_final(1, 0, "hi", None, 10).unwrap_err(), VoiceError::InvalidUtterance);
        assert_eq!(gate.query_final(1, 1, "  ", None, 10).unwrap_err(), VoiceError::EmptyTranscript);
        assert_eq!(gate.query_final(1, 1, "hi", Some(f64::INFINITY), 10).unwrap_err(), VoiceError::InvalidConfidence);
        let s = gate.stop(3, 8, Some("safety"), 30).unwrap();
        assert_eq!(s.kind(), &VoiceKind::Stop { reason: Some("safety".to_owned()) });
        assert!(!s.is_final(), "only query_final sets the marker");
        let r = gate.redirect(4, 9, &[7], 40).unwrap();
        assert!(!r.is_final());
    }

    #[test]
    fn truncation_is_utf8_safe_and_explained() {
        let (text, orig, trunc) = truncate_utterance("你好世界", 4);
        assert_eq!(text, "你");
        assert_eq!(orig, 12);
        assert!(trunc);
        let (text, orig, trunc) = truncate_utterance("abc", 3);
        assert_eq!((text.as_str(), orig, trunc), ("abc", 3, false));
    }

    #[test]
    fn state_merges_partials_dedupes_and_bounds_queue() {
        let mut state = VoiceState::new(2, 4);
        state.check_sequence(1).unwrap();
        assert_eq!(state.submit_query(1, 10, Some("abcdef"), None, 100).unwrap(), QueryAcceptance::New { utterance_id: 10 });
        assert_eq!(state.pending_len(), 1);
        assert_eq!(state.pending_of(10).unwrap().text, "abcd");
        assert!(state.pending_of(10).unwrap().truncated);
        state.check_sequence(2).unwrap();
        assert_eq!(state.submit_query(2, 10, Some("final"), Some(0.9), 110).unwrap(), QueryAcceptance::Updated { utterance_id: 10 });
        assert_eq!(state.pending_len(), 1, "partial update does not enqueue twice");
        assert_eq!(state.pending_of(10).unwrap().text, "fina");
        state.check_sequence(3).unwrap();
        assert_eq!(state.submit_query(3, 11, Some("second"), None, 120).unwrap(), QueryAcceptance::New { utterance_id: 11 });
        state.check_sequence(4).unwrap();
        assert_eq!(state.submit_query(4, 12, Some("overflow"), None, 130).unwrap_err(), VoiceError::QueueFull);
        assert_eq!(state.pending_len(), 2);
        assert_eq!(state.take_pending(10).unwrap().text, "fina");
        state.check_sequence(5).unwrap();
        assert_eq!(state.submit_query(5, 10, Some("late partial"), None, 140).unwrap(), QueryAcceptance::Duplicate { utterance_id: 10 });
        assert_eq!(state.pending_len(), 1);
        assert_eq!(state.supersede_pending(&[11, 11, 999]), vec![11]);
        assert_eq!(state.pending_len(), 0);
        state.check_sequence(6).unwrap();
        assert_eq!(state.submit_query(6, 11, Some("again"), None, 150).unwrap(), QueryAcceptance::Duplicate { utterance_id: 11 });
        assert_eq!(state.check_sequence(6).unwrap_err(), VoiceError::SequenceReplay);
        assert_eq!(state.check_sequence(0).unwrap_err(), VoiceError::InvalidSequence);
    }

    #[test]
    fn clear_pending_removes_queue_and_known_ids_stay_idempotent() {
        let mut state = VoiceState::new(2, 64);
        state.check_sequence(1).unwrap();
        state.submit_query(1, 5, Some("one"), None, 0).unwrap();
        state.check_sequence(2).unwrap();
        state.submit_query(2, 6, Some("two"), None, 0).unwrap();
        assert_eq!(state.clear_pending(), vec![5, 6]);
        assert_eq!(state.pending_len(), 0);
        assert_eq!(state.submit_query(3, 5, Some("again"), None, 0).unwrap(), QueryAcceptance::Duplicate { utterance_id: 5 });
    }

    #[test]
    fn final_marker_closes_pending_rejects_late_revisions_without_mutation_and_is_bounded_with_known() {
        let mut state = VoiceState::new(1, 64);
        assert_eq!(state.submit_query(1, 10, Some("early partial"), Some(0.2), 100).unwrap(), QueryAcceptance::New { utterance_id: 10 });
        assert_eq!(state.submit_query_final(2, 10, Some("final revision"), Some(0.9), 110).unwrap(), QueryAcceptance::Updated { utterance_id: 10 });
        assert!(state.is_finalized(10));
        let closed = state.pending_of(10).cloned().unwrap();
        assert_eq!(closed.text, "final revision");
        assert_eq!(closed.confidence, Some(0.9));
        assert_eq!(closed.seq, 2);
        assert_eq!(closed.at_us, 110);
        // Late non-final and late final revisions are both typed rejected and
        // leave every stored pending field (including stored seq/at_us) intact.
        assert_eq!(state.submit_query(3, 10, Some("late non-final"), Some(0.1), 120).unwrap_err(), VoiceError::UtteranceFinalized);
        assert_eq!(VoiceError::UtteranceFinalized.code(), "utterance_finalized");
        assert_eq!(state.submit_query_final(4, 10, Some("late final"), Some(0.05), 130).unwrap_err(), VoiceError::UtteranceFinalized);
        assert_eq!(state.pending_of(10), Some(&closed), "late revisions do not mutate pending text/confidence/seq/at_us");
        assert_eq!(state.pending_len(), 1);
        // Known non-pending non-finalized ids keep ordinary Duplicate; a final
        // marker arriving after dispatch/supersession cannot retroactively close.
        assert_eq!(state.take_pending(10).unwrap().text, "final revision");
        assert_eq!(state.submit_query_final(5, 10, Some("too late final"), None, 140).unwrap_err(), VoiceError::UtteranceFinalized, "already-finalized dispatched id stays finalized");
        assert_eq!(state.submit_query(6, 20, Some("nonfinal"), None, 150).unwrap(), QueryAcceptance::New { utterance_id: 20 });
        assert_eq!(state.take_pending(20).unwrap().text, "nonfinal");
        assert_eq!(state.submit_query_final(7, 20, Some("final after dispatch"), Some(0.3), 160).unwrap(), QueryAcceptance::Duplicate { utterance_id: 20 });
        assert!(!state.is_finalized(20), "final after known nonpending is ordinary Duplicate, no retroactive closure");
        assert_eq!(state.submit_query(8, 20, Some("ordinary duplicate"), None, 170).unwrap(), QueryAcceptance::Duplicate { utterance_id: 20 });
        // Finalized flags are bounded by the same known history (max_pending=1 -> 32 known ids).
        for n in 0..32u64 {
            let id = 1000 + n;
            assert_eq!(state.submit_query(100 + n, id, Some("new known id"), None, 200 + n).unwrap(), QueryAcceptance::New { utterance_id: id });
            let _ = state.take_pending(id).unwrap();
        }
        assert!(!state.is_known(10) && !state.is_finalized(10), "finalized id evicted with bounded known history");
        assert_eq!(state.submit_query(200, 10, Some("reused after eviction"), None, 300).unwrap(), QueryAcceptance::New { utterance_id: 10 });
    }

    #[test]
    fn clear_pending_retains_finalized_closure_and_late_state_rejection() {
        let mut state = VoiceState::new(2, 64);
        assert_eq!(state.submit_query(1, 30, Some("partial"), None, 0).unwrap(), QueryAcceptance::New { utterance_id: 30 });
        assert_eq!(state.submit_query_final(2, 30, Some("closed"), Some(0.8), 10).unwrap(), QueryAcceptance::Updated { utterance_id: 30 });
        assert!(state.is_finalized(30));
        // Stop uses clear_pending; it removes pending work but retains known/finalized ids.
        assert_eq!(state.clear_pending(), vec![30]);
        assert_eq!(state.pending_len(), 0);
        assert!(state.is_known(30) && state.is_finalized(30));
        assert_eq!(state.submit_query(3, 30, Some("late after clear/stop"), None, 20).unwrap_err(), VoiceError::UtteranceFinalized);
        assert_eq!(state.submit_query_final(4, 30, Some("late final after clear/stop"), None, 30).unwrap_err(), VoiceError::UtteranceFinalized);
        assert!(state.is_finalized(30));
    }

    #[test]
    fn optional_validity_is_half_open_refreshable_and_none_never_expires() {
        let gate = VoiceGate::local();
        assert_eq!(gate.query(1, 1, "legacy", None, 10).unwrap().valid_until_us(), None);
        let timed = gate.query(1, 1, "timed", None, 10).unwrap().with_valid_until_us(20);
        assert_eq!(timed.valid_until_us(), Some(20));
        assert_eq!(timed.text(), Some("timed"));
        assert_eq!(gate.query_final(1, 1, "legacy final", None, 10).unwrap().valid_until_us(), None);
        assert_eq!(gate.redirect(1, 1, &[2], 10).unwrap().with_valid_until_us(30).valid_until_us(), Some(30));
        assert_eq!(gate.stop(1, 1, None, 10).unwrap().with_valid_until_us(30).valid_until_us(), Some(30));

        let mut state = VoiceState::new(2, 64);
        state.check_sequence(1).unwrap();
        assert_eq!(state.submit_query_with_validity(1, 10, Some("timed"), None, 10, Some(20)).unwrap(), QueryAcceptance::New { utterance_id: 10 });
        assert_eq!(state.pending_of(10).unwrap().valid_until_us, Some(20));
        assert!(state.expire_pending(19).is_empty(), "still live at valid_until - 1");
        assert_eq!(state.expire_pending(20).len(), 1, "expired exactly at valid_until");
        assert!(state.is_known(10) && state.pending_len() == 0);
        assert_eq!(state.last_seq(), Some(1), "expiry consumes no sequence");
        assert_eq!(state.next_valid_until_us(), None);

        state.check_sequence(2).unwrap();
        state.submit_query_with_validity(2, 11, Some("legacy"), None, 30, None).unwrap();
        assert!(state.expire_pending(u64::MAX).is_empty(), "None keeps legacy no-TTL behavior");
        state.check_sequence(3).unwrap();
        state.submit_query_with_validity(3, 11, Some("refreshed"), None, 31, Some(100)).unwrap();
        assert_eq!(state.pending_of(11).unwrap().valid_until_us, Some(100));
        assert_eq!(state.next_valid_until_us(), Some(100));
        state.check_sequence(4).unwrap();
        state.submit_query_final_with_validity(4, 11, Some("closed"), None, 32, Some(200)).unwrap();
        assert_eq!(state.pending_of(11).unwrap().valid_until_us, Some(200));
        assert!(state.is_finalized(11));
        assert_eq!(state.expire_pending(199).len(), 0);
        assert_eq!(state.expire_pending(200).len(), 1);
        assert_eq!(state.submit_query(5, 11, Some("late"), None, 201).unwrap_err(), VoiceError::UtteranceFinalized);
        assert_eq!(state.last_seq(), Some(4), "pending expiry does not advance sequence");

        let mut keep = VoiceState::new(2, 64);
        keep.submit_query_with_validity(1, 20, Some("keep target"), None, 0, Some(10)).unwrap();
        keep.submit_query_with_validity(2, 21, Some("drop other"), None, 0, Some(10)).unwrap();
        let expired = keep.expire_pending_keeping(10, Some(20));
        assert_eq!(expired.iter().map(|pending| pending.utterance_id).collect::<Vec<_>>(), vec![21]);
        assert!(keep.pending_of(20).is_some(), "the update target is kept for its refresh");
        let expired = keep.expire_pending(10);
        assert_eq!(expired.iter().map(|pending| pending.utterance_id).collect::<Vec<_>>(), vec![20]);
        assert_eq!(keep.pending_len(), 0, "plain sweep still expires the kept target");
    }
}

