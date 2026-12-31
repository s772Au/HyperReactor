//! Host-local work selection. Only the Host mutates ownership or the index.
//! Transport threads already publish backlog/closure and wake the loop.
use super::{Host, ModelRound, ModelState, RoundId, pump_round};
use crate::{contract::config::RpmClass, stream_drain::Source};
use std::{collections::HashMap, num::NonZeroUsize, ops::Deref, sync::atomic::Ordering};

struct Position {
    index: usize,
    served: u64,
}

#[derive(Default)]
pub(in crate::host) struct ModelRounds {
    live: Vec<ModelRound>,
    positions: HashMap<RoundId, Position>,
    pass: u64,
    pub(in crate::host) limit: Option<NonZeroUsize>,
    // Scratch buffers. A nested child appended by pump_round belongs to
    // the next pass, just as with the original snapshot of round ids.
    ready: Vec<RoundId>,
    streams: Vec<(u64, RoundId)>,
}

// Expose the same read-only slice. All structural edits update the index.
impl Deref for ModelRounds {
    type Target = [ModelRound];
    fn deref(&self) -> &Self::Target {
        &self.live
    }
}

impl ModelRounds {
    pub(super) fn push(&mut self, round: ModelRound) {
        let pos = Position {
            index: self.live.len(),
            served: self.pass,
        };
        let previous = self.positions.insert(round.id, pos);
        debug_assert!(previous.is_none());
        self.live.push(round);
    }

    pub(in crate::host) fn swap_remove(&mut self, index: usize) -> ModelRound {
        let removed = self.live.swap_remove(index);
        self.positions.remove(&removed.id);
        if let Some(moved) = self.live.get(index) {
            self.positions
                .get_mut(&moved.id)
                .expect("indexed model round")
                .index = index;
        }
        removed
    }

    pub(super) fn take(&mut self, id: RoundId) -> Option<ModelRound> {
        let index = self.positions.get(&id)?.index;
        Some(self.swap_remove(index))
    }

    pub(super) fn take_all(&mut self) -> Vec<ModelRound> {
        self.positions.clear();
        std::mem::take(&mut self.live)
    }

    pub(in crate::host) fn get_mut_by_id(&mut self, id: RoundId) -> Option<&mut ModelRound> {
        let index = self.positions.get(&id)?.index;
        self.live.get_mut(index)
    }

    pub(in crate::host) fn by_id(&self, id: RoundId) -> Option<&ModelRound> {
        self.live.get(self.positions.get(&id)?.index)
    }
}

/// Only a stream waiting exclusively on its transport can be parked.
/// A receipt, a child, a barrier, cancellation, an archive publication or
/// a deferred action can make progress without a single new model token.
fn transport_only(host: &Host, round: &ModelRound) -> bool {
    round.state == ModelState::Streaming
        && round.next_effect_id == 0
        && round.calls.is_empty()
        && round.pending_calls.is_empty()
        && round.pending_macros.is_empty()
        && round.deferred.is_empty()
        && round.after_deferred.is_empty()
        && round.held.is_empty()
        && round.barrier.is_none()
        && round.refusals.is_empty()
        && !round.ended
        && round.aborted.is_none()
        && !round.owner_revoked(host.kernel())
        && !round.caller_twin.cancelled()
        && host
            .round(round.id)
            .is_some_and(|state| !state.cancel.cancelled())
}

pub(super) fn pump_ready(host: &mut Host, now: u64) {
    if host.llm_rounds.is_empty() {
        return;
    }
    let mut ready = std::mem::take(&mut host.llm_rounds.ready);
    let mut streams = std::mem::take(&mut host.llm_rounds.streams);
    let limit = host.llm_rounds.limit;
    host.llm_rounds.pass = host.llm_rounds.pass.saturating_add(1);
    let latest = host.bus.latest_seq();
    for index in 0..host.llm_rounds.len() {
        let round = &host.llm_rounds[index];
        if !host.is_estopped() && transport_only(host, round) {
            // Backlog is incremented before send and the wake happens
            // afterwards. Closing or overflowing an empty stream also wakes.
            let idle = round.queue.is_empty() && !round.closed.load(Ordering::SeqCst);
            let limited = limit.is_some()
                && !round
                    .config
                    .as_ref()
                    .is_some_and(|c| c.limits.budget.rpm_class == RpmClass::Voice);
            if idle || limited {
                if !idle {
                    streams.push((host.llm_rounds.positions[&round.id].served, round.id));
                }
                // The bus may have progressed independently of the transport.
                // Park only parsing, never the observation of an action.
                if round.bus_cursor < latest {
                    super::sync_timeline(&host.bus, &host.rounds, &mut host.llm_rounds.live[index]);
                }
                continue;
            }
        }
        ready.push(round.id);
    }
    if let Some(limit) = limit {
        // Only independent ordinary streams spend this allowance. New work
        // cannot overtake a ready stream deferred by the previous pass.
        if streams.len() > limit.get() {
            streams.sort_unstable();
            streams.truncate(limit.get());
            // Omitted streams still expose backlog/closed to next_wake_us.
        }
        ready.extend(streams.drain(..).map(|(_, id)| id));
    }
    for id in ready.drain(..) {
        if host.stop_checkpoint(now) {
            break;
        }
        pump_round(host, id, now);
    }
    host.llm_rounds.ready = ready;
    host.llm_rounds.streams = streams;
}
