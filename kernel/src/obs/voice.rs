//! Correlate a trusted final Query acknowledgement with one Host's event history.

use super::{EventKind, ObsEvent};
use crate::voice::{VoiceAck, VoiceAckKind, VoiceError};

/// Last confirmed milestone. A committed model round alone says nothing
/// about completion of a particular device action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalQueryProgress {
    /// The pending transcript was closed. No dispatch has been observed.
    Finalized,
    /// A Redirect withdrew the pending query.
    Withdrawn,
    /// The pending query failed before dispatch.
    Rejected,
    /// The Host stopped before dispatch.
    Stopped,
    /// The round started. It can still be settling a cancellation.
    Started(u64),
    Committed(u64),
    Aborted(u64),
}

/// Read a single, unfiltered event snapshot from the Host that produced
/// `ack`. The slice must include the explicit final marker and, for a
/// dispatched query, its round start. Missing evidence (including eviction)
/// or an ineligible acknowledgement returns `None`. Never infer a retry
/// or an action from this observation.
pub fn final_query_progress(ack: &VoiceAck, events: &[ObsEvent]) -> Option<FinalQueryProgress> {
    use FinalQueryProgress as P;

    let kind = match (ack.kind, ack.round) {
        (VoiceAckKind::Accepted, Some(_)) => "accepted",
        (VoiceAckKind::Queued, None) => "queued",
        (VoiceAckKind::Finalized, None) => "finalized",
        _ => return None,
    };
    if events
        .windows(2)
        .any(|p| p[0].seq.checked_add(1) != Some(p[1].seq))
    {
        return None;
    }
    let same_query =
        |e: &ObsEvent| e.data["seq"] == ack.seq && e.data["utterance_id"] == ack.utterance_id;
    let closed = events.iter().position(|e| {
        e.kind.as_str() == "voice.query.finalized" && same_query(e) && e.data["ack_kind"] == kind
    })?;

    // Immediate dispatch precedes its closure event. A queued final starts
    // later and only the same revision may supply its round number.
    let started = |e: &ObsEvent| e.kind.as_str() == "voice.query" && same_query(e);
    let dispatch = if ack.kind == VoiceAckKind::Accepted {
        events[..closed].iter().rposition(started)?
    } else {
        let mut position = None;
        for (i, e) in events.iter().enumerate().skip(closed + 1) {
            if started(e) {
                position = Some(i);
                break;
            }
            match e.kind.as_str() {
                "voice.redirected"
                    if e.data["superseded"]
                        .as_array()?
                        .iter()
                        .any(|id| *id == ack.utterance_id) =>
                {
                    return Some(P::Withdrawn);
                }
                // A replay can carry the exact same (seq, utterance_id).
                // Its refusal says nothing about the original queued work.
                "voice.rejected"
                    if same_query(e)
                        && e.data["reason"].as_str()? != VoiceError::SequenceReplay.code() =>
                {
                    return Some(P::Rejected);
                }
                _ if e.kind == EventKind::Estop => return Some(P::Stopped),
                _ => {}
            }
        }
        let Some(i) = position else {
            return Some(P::Finalized);
        };
        i
    };

    let entry = &events[dispatch];
    let round = entry.round?;
    let owner = entry.trigger?;
    if entry.data["status"] != "started"
        || entry.data["round"] != round
        || ack.round.is_some_and(|r| r != round)
    {
        return None;
    }
    let belongs = |e: &ObsEvent| e.round == Some(round) && e.trigger == Some(owner);
    // Model assembly can abort synchronously inside dispatch_turn, before
    // the Host gets back the round id and emits voice.query.
    let first = events[..dispatch]
        .iter()
        .rposition(|e| e.kind == EventKind::RoundStarted && belongs(e))?;
    for e in events[first + 1..].iter().filter(|e| belongs(e)) {
        match e.kind {
            EventKind::RoundCommitted => return Some(P::Committed(round)),
            EventKind::RoundAborted => return Some(P::Aborted(round)),
            _ => {}
        }
    }
    Some(P::Started(round))
}
