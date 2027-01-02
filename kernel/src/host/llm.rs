//! Model round executor: input assembly, the transport stream, protocol
//! parsing, intent handling, the branch commit and the lifecycle decision.
//!
//! A round is `Preparing` (assembly), `Executing` (the stream), `Draining`
//! (the model is done, effects are still reaching the device) and `Committing`
//! (the turn is back, deferred intents run, the branch is committed).
//!
//! Two kernel facts shape the executor. First, `Kernel::open_stream` takes the
//! turn: while the stream is open the kernel owns it, so every intent that
//! needs the turn itself — the management language, a reply, a signal, a call,
//! a context edit, a query, a program — runs in the committing phase, in the
//! order the model sealed it, with the tool result paired into the branch.
//! Effects do not wait: they are enqueued the moment they are sealed.
//! Second, only the Functions protocol accepts `tool_chunk`; Compact and
//! Symbols enter the kernel through `compact_delta` and `symbol_delta`, so a
//! sealed intent of those protocols is written back in the protocol's own
//! syntax and the kernel decodes it again under the recipe's offers.
//!
//! Owned by task T05. See `docs/ARCHITECTURE.md` section 6 and `docs/HOST-LLM.md`.
mod schedule;
pub(super) use schedule::ModelRounds;

use super::{
    Host,
    assembly::{self, Assembled, AssemblyError},
    intent::{Intent, IntentKind, Op},
    notices,
    intents::{self, Queued},
    payload_budget::{PayloadBudgetRefusal, PayloadPool},
    parser::{Event as ParseEvent, ParseError, Parser},
    round::{EffectLedger, Phase, RoundId},
};
use crate::{
    Decision, Handle, Turn,
    contract::TriggerConfig,
    inference::Protocol,
    obs::EventKind,
    prompt::{Block, Offer, Recipe},
    signals::{DeviceFailure, Poll, Reply},
    stream_drain::{ChannelSource, DrainLimits, Sealed as DrainSealed, Signal, Source, StreamDrain},
    timing::{BucketKey, ImageLoad},
    tools::{Error as ToolsError, Stream},
    transport::{CancelToken, EventSink, TransportEvent},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Per-round history budget for streamed text, independent of chunk size.
pub(super) const MAX_OUTPUT_TEXT: usize = 64 * 1024;

/// Round125 normal (non-macro) LLM round upstream EventSink bounds. The
/// nonblocking bounded queue holds at most this many transport events; each
/// single event payload is at most 4MiB UTF-8/JSON bytes; accepted queued
/// payload sum is at most 8MiB. Built-in policy, no config bypass. HTTP's
/// default `PumpOptions::max_stream_bytes` is 4MiB raw SSE, so valid normal
/// HTTP responses fit these allowances; larger Manual/Scripted responses are
/// deliberately rejected fail-closed at the bounded upstream queue.
pub const NORMAL_MODEL_EVENT_QUEUE_CAPACITY: usize = 8_192;
pub const NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES: u64 = 4 * 1024 * 1024;
pub const NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Host-wide accepted payload budget shared across all ordinary (non-macro)
/// LLM model streams in this Host instance. Every event actually drained/
/// accepted by a normal round's ChannelSource is atomically charged by exact
/// event_payload_size (including terminal usage/error payload); reservation
/// remains charged until that model stream completes/fails/cancels/closes, then
/// is released. 12MiB = 8MiB per-stream queued cap plus 4MiB peer headroom; it
/// also lets two individually valid <8MiB accepted streams genuinely contend
/// (global must be <16MiB for that). Independent from the macro Host budget.
pub const NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES: u64 = 12 * 1024 * 1024;

/// Stage of a model round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelState {
    /// The transport stream is open.
    Streaming,
    /// The stream ended; effects and held intents are still settling.
    Draining,
    /// The turn is back; deferred intents run and the branch is committed.
    Committing,
    /// The round ended.
    Done,
}

/// One call this round enqueued in the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallRecord {
    /// Kernel call id inside the round's current stream.
    pub id: u32,
    /// Stable round-wide effect id, the one every effect event carries.
    pub effect_id: u64,
    /// Sequence of the intent the call came from.
    pub seq: u64,
    /// Operation name, for a rejection reported after the fact.
    pub op: &'static str,
}

/// A barrier: everything sealed before it must settle before what follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Barrier {
    /// Calls already enqueued at sealing. Earlier intents can enqueue more
    /// calls after a reply or on a subsequent stream.
    pub before: usize,
}

/// What a sealed intent turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sealed {
    /// An effect enqueued in the kernel.
    Effect,
    /// An intent that needed the turn and ran on it while the stream was open.
    Turn,
    /// A command waiting for commit, or an action awaiting a dependency.
    Deferred,
    /// Text, a barrier, the end marker or a renewal.
    Other,
}

/// One call the round is waiting for.
pub struct PendingCall {
    pub seq: u64,
    pub queued: Queued,
    pub reply: Reply,
    pub deadline: Option<u64>,
}

/// A durable handoff waiting for its archive stamp. The Host alone can
/// construct it or inspect the not-yet-published conversation.
#[cfg(feature = "sqlite")]
pub struct PendingPublication {
    pub(super) point: Arc<crate::prompt::CachePoint>,
    output_count: usize,
    pub(super) deadline: u64,
}

/// One model round the host drives.
pub struct ModelRound {
    pub id: RoundId,
    pub source: Handle,
    /// Configuration version of the Trigger this round was emitted under.
    pub version: u64,
    pub stream: Stream,
    pub protocol: Protocol,
    pub parser: Parser,
    /// The symbol table the recipe binds, for writing an intent back.
    pub symbols: Vec<(char, IntentKind)>,
    /// Symbols whose bound action the host cannot express.
    pub unmappable: Vec<char>,
    pub config: Option<Arc<TriggerConfig>>,
    /// Host instant a committing round with an Edit intent first waited for
    /// its pending prefix to become visible. Bounded by the same visibility
    /// deadline as SQL rounds; cleared once the prefix is stamped or refused.
    pub archive_wait_since: Option<u64>,
    /// The archive writer is alive but temporarily has no queue room. The
    /// collected turn, suffix and output stay untouched in this round; a later
    /// step retries commit after the writer notifier wakes the host. This is
    /// not a terminal error and suppresses the `now + 1` self-retry wake.
    pub archive_backpressure: bool,
    /// Enqueued once, still unpublished. The original turn owns its staged
    /// children until this exact point is durable or the round is cancelled.
    #[cfg(feature = "sqlite")]
    pub pending_publication: Option<PendingPublication>,
    /// A stale Edit conflict: the round is aborted at the commit point so a
    /// concurrent in-flight round cannot overwrite the winning edit prefix.
    pub archive_conflict: Option<String>,
    /// Archive mapped-head version captured when this model round started.
    /// If it changes before commit (own/concurrent edit or another commit),
    /// the commit base must be the current head or an ancestor of it.
    pub archive_head_version: u64,
    /// Archive edit-barrier epoch captured when this model round started.
    /// Ordinary round commits bump only `head_version`; model/host archive
    /// edits and other explicit head mutations bump this epoch. When it moved,
    /// commit requires exact equality with the selected head, refusing a plain
    /// in-flight round stale after an Edit/set_head/recovery selection.
    pub archive_edit_epoch: u64,
    /// Monotonic transport sequence handed to the parser.
    pub seq: u64,
    /// Sequence the kernel's symbol decoder expects.
    pub kernel_seq: u64,
    /// The round's stream, drained in bounded batches
    /// (`docs/STREAM-DRAIN.md`): the transport's own channel with its backlog
    /// count, and the drain that hands events to the parser in order. The
    /// integration guide calls the queue `source`; the round's Trigger
    /// already owns that name here, so it is `queue`.
    pub queue: ChannelSource,
    pub drain: StreamDrain,
    /// Set by the sending end when the last sender is gone and the transport
    /// closed its channel. A stream that is over has to settle even when its
    /// queue is empty and no further wake is coming.
    pub closed: Arc<AtomicBool>,
    pub cancel: CancelToken,
    pub model: String,
    pub provider: String,
    pub bucket: BucketKey,
    pub image_load: ImageLoad,
    /// The suffix the request actually carried.
    pub suffix: Option<assembly::CommitSuffix>,
    /// Output items of the branch, in provider order.
    pub output: Vec<Value>,
    /// Prefix accounting for the host's synthesized assistant messages.
    pub stream_text: StreamText,
    /// Calls enqueued in the current kernel stream.
    pub calls: Vec<CallRecord>,
    /// Last stable effect id handed out in this round. It never resets when
    /// the round opens a second stream.
    pub next_effect_id: u64,
    /// Effects whose `effect.dispatched` this round has observed.
    pub dispatched_effects: BTreeSet<u64>,
    /// Effects this round has already reported with a terminal event.
    pub settled_effects: BTreeSet<u64>,
    /// A twin of the turn the round was opened with: macro invocations use it
    /// as their caller while the kernel owns the stream turn.
    pub caller_twin: Turn,
    /// Macro intents waiting for their invocation to settle; the round may not
    /// finish and commit before they deliver their receipts.
    pub pending_macros: BTreeSet<u64>,
    /// Intents held by a barrier.
    pub held: Vec<Queued>,
    /// Intents that need the turn, in sealing order.
    pub deferred: Vec<Queued>,
    /// Effects that depend on an intent which needs the turn: they run after
    /// it, in the committing phase.
    pub after_deferred: Vec<Queued>,
    /// The round already opened a second stream for the effects that waited.
    pub reopened: bool,
    /// What each sealed intent was.
    pub sealed: BTreeMap<u64, Sealed>,
    /// Whether each sealed intent that needs the turn succeeded.
    pub outcomes: BTreeMap<u64, bool>,
    pub barrier: Option<Barrier>,
    /// Explicit Functions wait to acknowledge when this barrier opens.
    pub wait_call_id: Option<String>,
    pub pending_calls: Vec<PendingCall>,
    /// Retained free-text fragments, when the configuration allows them.
    pub text: Vec<String>,
    pub renew: bool,
    /// `view` tool attempts of this round (accepted or refused after the
    /// policy gate) and accepted ones. A committed round with attempts and no
    /// other action extends the pure-observation streak.
    pub view_attempts: u32,
    pub view_accepted: u32,
    /// True until a non-view action/control intent is genuinely accepted by
    /// its executing layer (effect queued, call/signal accepted, non-renewal
    /// management succeeded, edit applied, macro published/invoked). Text,
    /// Wait, End, Renew, Reply, SQL reads, refused intents, invalid `view`
    /// calls and view attempts leave it true: they neither count as acting nor
    /// reset the pure-observation fuse.
    pub pure_view: bool,
    pub ended: bool,
    pub state: ModelState,
    /// The turn, once the kernel gave it back.
    pub turn: Option<Turn>,
    /// Why the round was aborted, once it was.
    pub aborted: Option<String>,
    /// True when the round was stopped by explicit cancellation, estop, or
    /// owner revocation; deferred state-mutating intents must not run while
    /// draining such a round.
    cancel_deferred: bool,
    /// Typed accepted-payload ledger refusal behind this round's abort, when
    /// the Host ledger refused the stream's next event. Carried additively on
    /// `round.aborted` as `payload_budget`; the `reason` text is unchanged.
    pub payload_budget_refusal: Option<PayloadBudgetRefusal>,
    pub first_token: bool,
    /// Intent sequences the host refused.
    pub refused: BTreeSet<u64>,
    /// Refusals waiting to be observed: `(seq, op, reason)`.
    pub refusals: Vec<(u64, &'static str, String)>,
    /// Actions admitted against output.max_actions, including selectors.
    pub actions: u32,
    /// Effects reported as stale before dispatch (never sent to the device).
    pub stale_actions: u32,
    pub timeline: crate::timing::RoundTimeline,
    /// The provider's own `usage` object from its terminal receipt, when one
    /// was received. Nothing here is inferred from the local request.
    pub usage: Option<Value>,
    /// Bus cursor of the last event this round looked at.
    pub bus_cursor: u64,
}

impl ModelRound {
    fn owner_revoked(&self, kernel: &crate::Kernel) -> bool {
        self.aborted.is_none()
            && self.state != ModelState::Done
            && kernel.lookup(self.source).is_some_and(|slot| slot.fully_revoked)
    }

    /// Whether the next step has something to do for this round without an
    /// outside event: a drain that can collect its stream, or a commit that
    /// can run. A round that waits for a transport event, a call reply or a
    /// device receipt has nothing to offer here; those producers wake the
    /// loop themselves.
    pub fn can_advance(&self, kernel: &crate::Kernel) -> bool {
        if self.owner_revoked(kernel) {
            return true;
        }
        if matches!(self.state, ModelState::Streaming | ModelState::Draining)
            && (intents::can_resume_effects(kernel, self) || self.barrier_clear(kernel))
        {
            return true;
        }
        match self.state {
            // A stream that still has events queued can take the next one in
            // the next step. The queue is visible, so this is not a poll: the
            // instant disappears as soon as the queue is empty.
            ModelState::Streaming => {
                self.queue.len() > 0 || self.closed.load(Ordering::SeqCst)
            }
            ModelState::Draining => {
                // An aborted round still has to settle: the step that aborted
                // it does not run `end_aborted`, and nothing outside the host
                // wakes the loop for a stream that is over. While its device
                // work is still in flight it waits for the receipt instead.
                self.settled(kernel)
                    && self.pending_macros.is_empty()
                    && (self.aborted.is_some() || self.may_collect())
            }
            ModelState::Committing => {
                #[cfg(feature = "sqlite")]
                if self.pending_publication.is_some() {
                    return false;
                }
                self.pending_calls.is_empty()
                    && self.pending_macros.is_empty()
                    && !self.archive_backpressure
            }
            ModelState::Done => false,
        }
    }

    /// Every call of this round reached a terminal state.
    pub fn settled(&self, kernel: &crate::Kernel) -> bool {
        self.calls.iter().all(|call| {
            kernel
                .status(self.stream, call.id)
                .is_none_or(|status| !matches!(status, crate::tools::Status::Waiting | crate::tools::Status::Running))
        })
    }

    /// A barrier may itself depend on work that needs the collected turn.
    /// The held tail stays parked across collection and a subsequent stream.
    fn may_collect(&self) -> bool {
        if self.barrier.is_some() {
            !self.deferred.is_empty()
        } else {
            self.held.is_empty()
        }
    }

    /// All new intents are held, so any outstanding work predates the barrier.
    fn barrier_clear(&self, kernel: &crate::Kernel) -> bool {
        self.barrier.is_some()
            && self.aborted.is_none()
            && self.pending_calls.is_empty()
            && self.pending_macros.is_empty()
            && self.deferred.is_empty()
            && self.after_deferred.is_empty()
            && self.settled(kernel)
    }

    /// Append a tool result to the branch, paired with its call.
    pub fn tool_result(&mut self, queued: &Queued, value: Value) {
        self.outcomes.insert(queued.intent.seq, true);
        self.push_receipt(queued, value);
    }

    /// A protocol end marker and text-protocol controls have no tool call.
    /// Keep those controls silent in the next request.
    pub(super) fn control_result(&mut self, call_id: Option<String>, status: &str) {
        if let Some(id) = call_id {
            push_function_result(&mut self.output, &id, json!({"status": status}));
        }
    }

    fn push_receipt(&mut self, queued: &Queued, value: Value) {
        if let Some(call_id) = &queued.call_id {
            push_function_result(&mut self.output, call_id, value);
        } else {
            // Compact and Symbols have no call to pair a result with: the
            // receipt enters the branch as a note the next round reads.
            self.output.push(json!({
                "role": "user",
                "content": [{"type": "input_text", "text": format!("[host] {value}")}],
            }));
        }
    }

    /// A short error receipt; the intent is not executed.
    pub fn refuse(&mut self, queued: &Queued, reason: &str) {
        self.refuse_receipt(queued, reason, json!({"error": reason}));
    }

    /// A refused intent with a caller-provided structured receipt. The intent is
    /// still marked refused/not executed; only the data the model reads gains
    /// truthful counts and per-attempt reasons instead of a bare error string.
    pub fn refuse_receipt(&mut self, queued: &Queued, reason: &str, value: Value) {
        self.refused.insert(queued.intent.seq);
        self.outcomes.insert(queued.intent.seq, false);
        self.refusals.push((
            queued.intent.seq,
            intent_name(&queued.intent),
            reason.to_owned(),
        ));
        self.push_receipt(queued, value);
    }

    /// Append model text to the branch as an assistant message.
    pub fn push_text(&mut self, text: &str) {
        self.stream_text.push(&mut self.output, text);
    }

    pub(super) fn push_free_text(&mut self, text: &str) {
        self.stream_text.push_free(&mut self.output, &mut self.text, text);
    }
}

/// This accounts for fragments synthesized by the host. A provider's
/// completed item has separate identity and must never be extended in place.
#[derive(Default)]
pub struct StreamText {
    original: u64,
    retained: usize,
    last: Option<usize>,
}

impl StreamText {
    /// Bytes received for synthesized assistant messages in this round.
    pub fn original_bytes(&self) -> u64 {
        self.original
    }

    /// Bytes actually appended to those messages in this round.
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// Whether a fragment no longer fit in the history budget.
    pub fn truncated(&self) -> bool {
        self.original > self.retained as u64
    }

    fn push_free(&mut self, output: &mut Vec<Value>, free: &mut Vec<String>, text: &str) {
        let kept = self.push(output, text);
        if !kept.is_empty() {
            free.push(kept.to_owned());
        }
    }

    fn push<'s>(&mut self, output: &mut Vec<Value>, text: &'s str) -> &'s str {
        let cut = self.truncated();
        self.original = self.original.saturating_add(text.len() as u64);
        // Once a character doesn't fit, never fill the gap with a later
        // fragment. The history must be a prefix of the original stream.
        if cut || text.is_empty() {
            return "";
        }
        let mut n = text.len().min(MAX_OUTPUT_TEXT - self.retained);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        if n == 0 {
            return "";
        }
        self.retained += n;
        let kept = &text[..n];
        if let Some(i) = self.last
            && i + 1 == output.len()
            && let Some(Value::String(existing)) = output[i]
                .get_mut("content")
                .and_then(|parts| parts.get_mut(0))
                .and_then(|p| p.get_mut("text"))
        {
            existing.push_str(kept);
        } else {
            self.last = Some(output.len());
            output.push(json!({
                "role": "assistant",
                "content": [{"type": "output_text", "text": kept}],
            }));
        }
        kept
    }
}

/// Handle a budget-triggered fitting compaction plan: record/report it, and
/// when authorized by the trusted host (and allowed by the archive Edit ACL)
/// apply it and retry this same round once. Unauthorized or failed compaction
/// sends no over-budget request; the round fails with an OverBudget reason.
#[cfg(feature = "sqlite")]
fn compaction_required(
    host: &mut Host,
    id: RoundId,
    now: u64,
    plan: &crate::budget::CompactionPlan,
    depth: u8,
) {
    let Some(source) = host.round(id).map(|round| round.source) else {
        return;
    };
    host.record_compaction_plan(source, plan, now);
    if depth == 0 && host.compaction_authorized(source) {
        match apply_compaction_plan(host, id, plan) {
            Ok(_applied) => {
                start_at(host, id, now, 1);
                return;
            }
            Err(reason) => {
                host.fail_round(
                    id,
                    &format!("input assembly failed: authorized compaction could not be applied: {reason}"),
                    now,
                );
                return;
            }
        }
    }
    let over_by = plan.before_tokens.saturating_sub(plan.limit);
    let steps = plan.steps.len();
    let kinds: Vec<String> = plan.steps.iter().map(|step| format!("{:?}", step.kind)).collect();
    let why = if depth > 0 {
        format!("authorized compaction ran but the request still exceeds the window; plan_steps={steps} kinds={kinds:?}")
    } else {
        format!("history compaction needs an authorization this round does not hold; plan_steps={steps} kinds={kinds:?}; call Host::authorize_compaction")
    };
    host.fail_round(
        id,
        &format!("input assembly failed: OverBudget {{ over_by: {over_by}, blockers: [\"{why}\"] }}"),
        now,
    );
}

/// Apply every step of a fitting compaction plan to the checkpoint the
/// in-flight turn runs from. Each step is one `ArchiveHost::edit` (checked
/// against the archive ACL, all-or-nothing per edit: a tool call and its
/// result stay together or the edit is refused) publishing a new immutable
/// node; the turn and the slot are retargeted to the resulting prefix.
#[cfg(feature = "sqlite")]
fn apply_compaction_plan(
    host: &mut Host,
    id: RoundId,
    plan: &crate::budget::CompactionPlan,
) -> Result<usize, String> {
    use crate::archive_host::{ArchiveHost, EditOp as ArchiveEditOp, RoundRef};
    let Some(source) = host.round(id).map(|round| round.source) else {
        return Err("the round disappeared".into());
    };
    let ring = host.harness().kernel().ring(source).unwrap_or(crate::Ring::System);
    let mut applied = 0usize;
    for step in &plan.steps {
        // Compact the node the in-flight turn actually runs from (its recipe
        // point's stored id), not an unrelated mapped head.
        let node = host
            .round(id)
            .and_then(|round| round.turn.as_ref())
            .and_then(ArchiveHost::turn_prefix)
            .and_then(|point| host.archive().node_of(&point))
            .ok_or_else(|| {
                format!(
                    "step {applied} ({:?}) has no visible archived checkpoint for the round prefix",
                    step.kind
                )
            })?;
        let ops: Vec<ArchiveEditOp> = step
            .ops
            .iter()
            .map(|op| match op {
                crate::budget::Op::Keep(n) => ArchiveEditOp::Keep(*n as u64),
                crate::budget::Op::Delete(n) => ArchiveEditOp::Delete(*n as u64),
                crate::budget::Op::Edit(n, text) => ArchiveEditOp::Edit(*n as u64, text.clone()),
            })
            .collect();
        let round_ref = RoundRef::trigger(source, ring, node);
        let outcome = host
            .archive_mut()
            .edit(&round_ref, &ops)
            .map_err(|error| format!("step {applied} ({:?}): {error}", step.kind))?;
        // Rebase the same in-flight turn and the slot's future rounds onto
        // the newly published immutable node.
        let Some(round) = host.round_mut(id) else {
            return Err("the round disappeared after an edit".into());
        };
        let Some(turn) = round.turn.as_mut() else {
            return Err("the round carries no in-flight turn".into());
        };
        ArchiveHost::rebase_turn(turn, &outcome)
            .map_err(|error| format!("step {applied} ({:?}): rebase failed: {error}", step.kind))?;
        host.kernel_mut()
            .retarget_prompt_from(source, outcome.prefix.clone(), Some(outcome.node));
        applied += 1;
    }
    Ok(applied)
}

/// Without the archive-backed host there is nothing to edit: report the
/// over-budget failure exactly as before.
#[cfg(not(feature = "sqlite"))]
fn compaction_required(
    host: &mut Host,
    id: RoundId,
    now: u64,
    plan: &crate::budget::CompactionPlan,
    _depth: u8,
) {
    let over_by = plan.before_tokens.saturating_sub(plan.limit);
    host.fail_round(
        id,
        &format!(
            "input assembly failed: OverBudget {{ over_by: {over_by}, blockers: [\"compaction needs the archive-backed context host\"] }}"
        ),
        now,
    );
}

/// Whether a round's configuration carries an enabled SQL input block that
/// must read the shared archive (a `signal` SQL block is resolved by the
/// kernel from the signal payload and never touches the archive).
#[cfg(feature = "sqlite")]
fn round_reads_sql(host: &Host, state: &super::round::RoundState) -> bool {
    state.config.as_deref().is_some_and(|config| {
        config.input.blocks.iter().any(|block| {
            block.enabled && block.kind == crate::contract::config::BlockKind::Sql && block.source.as_deref() != Some("signal")
                && block.source.as_deref().and_then(|source| source.strip_prefix("sql:")).is_some_and(|name| {
                    host.archive().sql().program(name).is_some()
                })
        })
    })
}

/// Start the model round the scheduler emitted. Assembly failures end the
/// round with a reason; nothing is sent.
pub fn start(host: &mut Host, id: RoundId, now: u64) {
    start_at(host, id, now, 0);
}

/// Whether the archived nodes the in-flight prefix contains are readable by
/// the round's current principal. Labels or category clearance can change
/// after a recipe was bound (host relabel, class revocation, grant revoke);
/// the next round must not send raw protected bytes merely because a stale
/// recipe still points at them. Unarchived prefixes have nothing to gate.
#[cfg(feature = "sqlite")]
fn round_prefix_authorized(host: &mut Host, id: RoundId) -> bool {
    let Some(state) = host.round(id) else { return true; };
    let Some(turn) = state.turn.as_ref() else { return true; };
    let Some(recipe) = turn.recipe.as_ref() else { return true; };
    if !host.archive().is_wired() { return true; }
    // A direct definition and its own follow history stay host-supplied.
    // A different Trigger inheriting even that same root needs its own Read,
    // including when the creator had no named archive anchor.
    let source = state.source;
    let dynamic = !host.static_archive_owner(source);
    if recipe.anchor_node.is_none() && !dynamic { return true; }
    let Some(who) = host.archive().principal_for(source, turn.ring()) else {
        return false;
    };
    let mut cursor = Some(&recipe.point);
    while let Some(point) = cursor {
        if let Some(node) = host.archive().node_of(point) {
            // A writer can stamp the point between the grant pass and this
            // lookup. Only finish a first binding for the current recipe.
            if dynamic && !host.archive_prefix_reads.contains(&(source, node)) {
                let current = host.kernel().lookup(source).and_then(|s| s.recipe.as_ref());
                if !current.is_some_and(|r| Arc::ptr_eq(&r.point, &recipe.point))
                    || host.bind_dynamic_prefix(source, node).is_err()
                {
                    return false;
                }
            }
            // prefix_for checks the entire structural chain, including each
            // ancestor. Do not load the same history again for every parent.
            return host.archive().prefix_for(&who, node).is_ok();
        } else if let Some(provenance) = point.inherited_provenance() {
            // A budget-trimmed self-contained root is not persisted until its
            // first commit. It carries the source-lineage class union and max
            // clearance, so the next request must already meet those masks;
            // otherwise a default-credential child could consume the copied
            // labeled items before the root is stamped.
            let classes = crate::history::ContentClass::from_bits(provenance.content_classes);
            if (classes.bits() & !who.allowed_classes().bits()) != 0
                || provenance.clearance > i64::from(who.clearance())
            {
                return false;
            }
        }
        cursor = point.parent();
    }
    true
}

/// The body of [`start`] with a one-retry guard: `compaction_depth == 1`
/// means an authorized compaction was just applied to this round, so a
/// second CompactionRequired fails explicitly instead of looping.
fn start_at(host: &mut Host, id: RoundId, now: u64, compaction_depth: u8) {
    // A stale recipe or a host credential downgrade must block the next round
    // before assembly/transport; already-sent requests are not recalled.
    #[cfg(feature = "sqlite")]
    if !round_prefix_authorized(host, id) {
        host.fail_round(id, "input assembly failed: history prefix is not authorized for this principal", now);
        return;
    }
    // Stop is consumed at the start of model work and again before the
    // request can be sent: a long symbol refresh/assembly must not leak a new
    // model request after the local Stop latch was set.
    if host.stop_checkpoint(now) || host.is_estopped() {
        return;
    }
    // A queued SQL-change signal carries derived rows; re-validate its
    // read-authorization epoch before any of it is rendered into the request.
    #[cfg(feature = "sqlite")]
    host.verify_inflight_signal_payload(id);
    // Refresh live macro grants/approvals and the new turn's symbol offers
    // before assembly renders the Actions menu. An already started round is
    // not affected because this runs once per round.
    host.refresh_round_symbols(id, now);
    // The per-round recipe swaps configured capture feeds for the view feed
    // when this round was dispatched with a view reservation. The slot's
    // bound recipe is unchanged; Arc::make_mut clones the round's copy.
    if host.round(id).is_some_and(|state| state.view.is_some()) {
        host.install_view_recipe(id);
    }
    let Some(state) = host.round(id) else {
        return;
    };
    #[cfg(feature = "sqlite")]
    if round_reads_sql(host, state) && host.archive().is_wired()
        && state.context_read.is_none() && !host.archive().writes_ready()
    {
        let read = host.archive().begin_context_read();
        if let Some(round) = host.round_mut(id) {
            round.context_read = read;
        }
        // Keep the turn in the round table and let the host loop retry once the
        // writer has committed; no scheduler thread and no other round waits.
        host.defer_archive_round(id, now);
        return;
    }
    let source = state.source;
    let round_version = state.version.get();
    let result = assembly::assemble_dispatch(host, state, now);
    // The fence belongs to this assembly only. A compaction retry on a
    // newly edited branch must sample the writer again.
    #[cfg(feature = "sqlite")]
    if state.context_read.is_some() && let Some(round) = host.round_mut(id) {
        round.context_read = None;
    }
    let assembled = match result {
        Ok(assembled) => assembled,
        // The budget-triggered compaction plan fits the history window. Report
        // it; when the trusted host authorized this Trigger (and the archive
        // Edit ACL allows it), execute every step on committed history as new
        // immutable node(s) and assemble the same round again.
        Err(AssemblyError::CompactionRequired { plan }) => {
            compaction_required(host, id, now, &plan, compaction_depth);
            return;
        }
        Err(error) => {
            let feed = match &error {
                AssemblyError::MissingInput { feed } | AssemblyError::NoObservation { feed } => {
                    *feed
                }
                _ => None,
            };
            if let AssemblyError::MediaShortfall { block, feed, required, available } = &error {
                host.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed,
                        "block": block,
                        "count": required - available,
                        "required": required,
                        "available": available,
                        "reason": "insufficient media in final input",
                    }),
                );
            } else if feed.is_some() || matches!(error, AssemblyError::NoObservation { .. }) {
                host.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed,
                        "count": 1,
                        "reason": "no prepared block; the round has no usable observation",
                    }),
                );
            }
            host.fail_round(id, &format!("input assembly failed: {error:?}"), now);
            return;
        }
    };
    let Assembled {
        request: mut dispatch,
        suffix_blocks,
        commit_suffix,
        image_load,
        report,
        degradations,
        missing,
        evidence_us,
        evidence_deadline_us,
        used_images,
        model,
        provider,
    } = assembled;
    // An LLM round may have been started by an evidence-bearing caller (for
    // example a frame-reading Program or Macro). Assembly's own image bounds
    // may tighten what it inherited, but must never erase or raise the earlier
    // anchor/deadline that begin_round put on the Turn and RoundState. Keep the
    // generation already seeded there; it is deliberately not derived from
    // the current scene here. Ordinary image-free model rounds have no
    // inherited values and keep the exact previous Some/None result.
    let inherited = host.round(id).map_or((None, None), |state| {
        (state.evidence_us, state.evidence_deadline_us)
    });
    let evidence_us = match (inherited.0, evidence_us) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let evidence_deadline_us = match (inherited.1, evidence_deadline_us) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(state) = host.round_mut(id) {
        state.evidence_us = evidence_us;
        state.evidence_deadline_us = evidence_deadline_us;
    }
    // Remember the original provenance of every image URL this request used.
    // History copies only the URL, so a later round reading that committed
    // image resolves the same captured_us/deadline instead of treating it as new.
    host.remember_image_evidence(used_images);
    // A trusted local Voice Query travels as one bounded data value in this
    // round's outgoing request only. It is never committed to history, never
    // stored on disk and carries no right or authority. Assembly already saw
    // the payload as the signal observation, so NoObservation cannot reject a
    // pure voice round before this point.
    if let Some(text) = host.round(id).and_then(|state| state.voice_payload.as_ref()).map(|voice| voice.input_text()) {
        dispatch.request.input.push(json!({
            "role": "user",
            "content": [{"type": "input_text", "text": text}]
        }));
    }
    if host.stop_checkpoint(now) || host.is_estopped() {
        return;
    }
    // The volatile tail is computed while the round still holds its Turn (so
    // an actual Grace round is visible), then appended only to the final
    // outgoing request below. Nothing is written to `round.suffix`,
    // `commit_suffix` or a CachePoint; no reassembly can add it twice.
    let notice = host.round(id).map(|round| notices::round_notice(host, round, now));
    let Some(mut turn) = host.rounds.take_turn(id) else {
        host.fail_round(id, "the round lost its turn", now);
        return;
    };
    if let Some(text) = notice {
        notices::append_to_request(&mut dispatch.request, &text);
    }
    let protocol = turn.profile().protocol;
    let recipe = turn.recipe.clone();
    let (parser, symbols, unmappable) = match parser_for(protocol, recipe.as_deref()) {
        Ok(parser) => parser,
        Err(error) => {
            if let Some(state) = host.round_mut(id) {
                state.turn = Some(turn);
            }
            host.fail_round(id, &format!("the symbol table is not usable: {error}"), now);
            return;
        }
    };
    // A Stop that arrived during notice/parser preparation is checked again
    // before the Turn enters the kernel stream. Restore it into the round so
    // the existing estop path aborts it; no request is sent after this point.
    if host.stop_requested() {
        if let Some(state) = host.round_mut(id) {
            state.turn = Some(turn);
        }
        let _ = host.stop_checkpoint(now);
        return;
    }
    // Assembly already refused a host without a model transport.
    let Some(transport) = host.model.clone() else {
        unreachable!("assembly refuses a round without a model transport");
    };
    // Never log an unsent request as pending when a shared model or
    // accelerator is full. Any later failure drops this local reservation.
    if let Err(reason) = transport.reserve_dispatch(&mut dispatch) {
        if let Some(state) = host.round_mut(id) {
            state.turn = Some(turn);
        }
        host.fail_round(id, &reason, now);
        return;
    }
    let cancel = CancelToken::new();
    // The transport sends through this sink: it counts an event before it
    // sends it, wakes the host after it, and marks the stream closed when the
    // last sender is gone. The round's queue is the transport's own channel;
    // no forwarder thread sits in between.
    let (sink, rx, backlog, closed) = EventSink::new_bounded(
        {
            let stop = host.stop_handle();
            move || stop.wake()
        },
        NORMAL_MODEL_EVENT_QUEUE_CAPACITY,
        NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES,
        NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES,
    );
    let overflowed = sink.overflowed();
    let queued_bytes = sink.queued_bytes();
    // Granular write-ahead before the transport can receive the external
    // model request. A crash after this point and before the step boundary
    // must still report the request as interrupted, with its round/root/id.
    let round_meta = host.round(id).map(|r| (r.source, r.root_round));
    let descriptor = crate::checkpoint::PendingItem {
        kind: "model_request".to_owned(),
        id: format!("model:round:{}", id.get()),
        round: Some(id.get()),
        trigger: round_meta.map(|(source, _)| crate::host::recovery::hc(source)),
        round_root: round_meta.map(|(_, root)| root.get()),
        macro_id: None,
        macro_version: None,
        epoch: Some(id.get()),
    };
    // Keep the Turn local until the durable write succeeds. An unsent
    // stream is not yet in llm_rounds, so cancel_all cannot reclaim it.
    if !host.checkpoint_record_dispatch(descriptor, now) {
        host.kernel_mut().fail(turn);
        host.abort_round_without_turn(id, "the durable pending descriptor for the model request could not be written", now);
        return;
    }
    // Stop can arrive while the write-ahead file is being synced.
    if host.stop_requested() {
        if let Some(state) = host.round_mut(id) {
            state.turn = Some(turn);
        }
        host.stop_checkpoint(now);
        return;
    }
    turn.set_evidence(evidence_us, evidence_deadline_us);
    // Intent dispatch must use the same evidence as the stream Turn: the model's
    // own assembled images can tighten or add evidence after begin_round, so
    // capture this twin only after the merged bounds (and inherited generation)
    // are on the Turn. This includes macros started by a later model intent.
    let caller_twin = turn.twin();
    let stream = match host.kernel_mut().open_stream(turn, now) {
        Ok(stream) => stream,
        Err(turn) => {
            if let Some(state) = host.round_mut(id) {
                state.turn = Some(turn);
            }
            host.fail_round(id, "the kernel refused to open a model stream", now);
            return;
        }
    };
    // No model round owns the stream until after this handoff. A stop
    // during open_stream must release it here without invoking transport.
    if host.stop_requested() {
        let kernel = host.harness.kernel_mut();
        let _ = kernel.abort_stream(stream, now);
        let _ = kernel.collect_stream(stream, &mut host.window);
        host.abort_round_without_turn(id, "stopped before model dispatch", now);
        host.stop_checkpoint(now);
        return;
    }
    transport.stream_dispatch(dispatch, cancel.clone(), sink);
    // The drain wakes the host's own loop when it first sees the source
    // closed, and reads the host's clock for its time bound: under `run()` that
    // is the real clock, under an injected clock it is frozen and the event
    // and byte bounds alone bound a batch (`docs/STREAM-DRAIN.md`, section 4).
    let stop = host.stop_handle();
    let clock = host.clock.clone();
    let drain = StreamDrain::with_clock(move || stop.wake(), move || clock.now_us());
    let queue = ChannelSource::with_global_payload_budget(
        rx, backlog, overflowed, queued_bytes,
        host.payload_budget.clone(),
    );
    host.model_requests += 1;
    let profile = profile_of(host, id);
    let bucket = host.latency.key(
        &model,
        &provider,
        profile.0,
        profile.1,
        image_load,
    );
    let capture = capture_window(host, id, recipe.as_deref());
    if let Some(state) = host.round_mut(id) {
        state.stream = Some(stream);
        state.phase = Phase::Executing;
        state.timeline.sent_us = Some(now);
        state.timeline.input_ready_us = Some(now);
        state.timeline.capture_start_us = capture.0;
        state.timeline.capture_end_us = capture.1;
    }
    let timeline = host.round(id).map(|state| state.timeline).unwrap_or_default();
    let media: Vec<Value> = host
        .round(id)
        .map(|state| state.media.iter().map(|report| report.to_json()).collect())
        .unwrap_or_default();
    let view: Option<Value> = host
        .round(id)
        .and_then(|state| state.view.as_ref())
        .map(|view| view.event_json());
    host.bus.emit(
        now,
        EventKind::RoundAssembled,
        Some(source),
        Some(id.get()),
        json!({
            "model": model,
            "provider": provider,
            "protocol": protocol_name(protocol),
            "blocks": suffix_blocks,
            "input_tokens": report.input_tokens,
            "total_tokens": report.total_tokens,
            "degraded": degradations.iter().map(|d| d.reason()).collect::<Vec<_>>(),
            "missing_feeds": missing,
            "media": media,
            "view": view,
        }),
    );
    for feed in &missing {
        host.bus.emit(
            now,
            EventKind::FrameMissing,
            Some(source),
            Some(id.get()),
            json!({
                "feed": feed,
                "count": 1,
                "reason": "no frame in the requested window; the request says so",
            }),
        );
    }
    host.llm_rounds.push(ModelRound {
        id,
            source,
            version: round_version,
        stream,
        protocol,
        parser,
        symbols,
        unmappable,
        config: host.round(id).and_then(|state| state.config.clone()),
        archive_wait_since: None,
        archive_backpressure: false,
        #[cfg(feature = "sqlite")]
        pending_publication: None,
        archive_conflict: None,
        archive_head_version: {
            #[cfg(feature = "sqlite")]
            {
                host.archive().head_version(Some(source))
            }
            #[cfg(not(feature = "sqlite"))]
            {
                0
            }
        },
        archive_edit_epoch: {
            #[cfg(feature = "sqlite")]
            {
                host.archive().edit_epoch(Some(source))
            }
            #[cfg(not(feature = "sqlite"))]
            {
                0
            }
        },
        seq: 0,
        kernel_seq: 0,
        queue,
        drain,
        closed,
        cancel,
        model,
        provider,
        bucket,
        image_load,
        suffix: commit_suffix,
        output: Vec::new(),
        stream_text: StreamText::default(),
        calls: Vec::new(),
        next_effect_id: 0,
        dispatched_effects: BTreeSet::new(),
        settled_effects: BTreeSet::new(),
        caller_twin,
        pending_macros: BTreeSet::new(),
        held: Vec::new(),
        deferred: Vec::new(),
        after_deferred: Vec::new(),
        reopened: false,
        sealed: BTreeMap::new(),
        outcomes: BTreeMap::new(),
        barrier: None,
        wait_call_id: None,
        pending_calls: Vec::new(),
        text: Vec::new(),
            renew: false,
            view_attempts: 0,
            view_accepted: 0,
            pure_view: true,
            ended: false,
        state: ModelState::Streaming,
        turn: None,
        aborted: None,
        cancel_deferred: false,
        payload_budget_refusal: None,
        first_token: false,
        refused: BTreeSet::new(),
        refusals: Vec::new(),
        actions: 0,
        stale_actions: 0,
        timeline,
        usage: None,
        // Start at the sequence captured when this round began, before its
        // RoundStarted/RoundAssembled events. Old retained events belong to
        // other rounds and cannot match this id; all events for this round are
        // after this cursor and still observed by sync_timeline.
        bus_cursor: host.round(id).map_or(0, |round| round.bus_start_seq),
    });
}

/// Dispatch is global. A device receipt can free a lane before the macro
/// runner has seen the failure that should withdraw its queued sibling.
/// The current model round is temporarily outside the host's round list,
/// so leave dispatch to the regular post-runner pass in this same drive.
fn dispatch_during_model_pump(host: &mut Host, now: u64) {
    if !super::macro_host::has_pending_effects(host) {
        host.dispatch_effects(now);
    }
}

/// Advance ready model rounds without blocking on the transport.
pub fn pump(host: &mut Host, now: u64) {
    schedule::pump_ready(host, now);
}

/// Whether **all** in-flight model rounds can advance by internal state
/// transitions alone, with no external effect, tool call, held turn, timer,
/// or cancellation pending. The list must be non-empty. Used by `step_inner`
/// to grant the same host step bounded extra passes instead of asking the
/// caller to wake again at now+1us for Draining→Committing→Done.
///
/// The quantifier is deliberately `all`: an extra pass calls the global
/// `drive` / `llm::pump`, which walks every round. If even one round is
/// Streaming (a backlog or an open stream), waiting on a tool/effect, held,
/// aborted or otherwise non-clean, there must be no extra pass: every round
/// keeps the existing one-batch-per-step / single-pump path. Only when every
/// round is clean may the same step finish their internal transitions.
pub(super) fn all_rounds_immediately_ready(host: &Host) -> bool {
    if host.is_estopped() || host.llm_rounds.is_empty() {
        return false;
    }
    host.llm_rounds.iter().all(|round| {
        if round.state != ModelState::Draining && round.state != ModelState::Committing {
            return false;
        }
        if round.aborted.is_some()
            || round.turn.as_ref().is_some_and(Turn::cancelled)
            || host.round(round.id).is_some_and(|state| state.cancel.cancelled())
        {
            return false;
        }
        if !round.calls.is_empty()
            || !round.pending_calls.is_empty()
            || !round.pending_macros.is_empty()
            || !round.deferred.is_empty()
            || !round.after_deferred.is_empty()
        {
            return false;
        }
        match round.state {
            ModelState::Draining => {
                round.held.is_empty()
                    && round.barrier.is_none()
                    && round.settled(host.kernel())
                    && round.can_advance(host.kernel())
            }
            ModelState::Committing => round.can_advance(host.kernel()),
            ModelState::Streaming | ModelState::Done => false,
        }
    })
}

/// Cancel one model round: the transport is asked to stop, the kernel stream
/// is aborted and the device withdraws what has not started.
pub fn cancel_round(host: &mut Host, id: RoundId, reason: &str, now: u64) {
    let Some(mut round) = host.llm_rounds.take(id) else {
        return;
    };
    round.cancel_deferred = true;
    abort(host, &mut round, reason, now);
    if !end_aborted(host, &mut round, now) {
        // Effects are still in flight; the next step settles them.
        host.llm_rounds.push(round);
    }
}

/// Ask every model round to stop. The estop path calls it.
pub fn cancel_all(host: &mut Host, reason: &str, now: u64) {
    let rounds = host.llm_rounds.take_all();
    for mut round in rounds {
        round.cancel_deferred = true;
        abort(host, &mut round, reason, now);
        if !end_aborted(host, &mut round, now) {
            // Kept for the next step: its effects are still settling.
            host.llm_rounds.push(round);
        }
    }
}

// pump_round temporarily removes its round from llm_rounds. A Stop
// consumed inside the device bridge cannot reach it through cancel_all.
fn cancel_detached(host: &mut Host, mut round: ModelRound, now: u64) {
    let reason = host.estop_reason().unwrap_or("cancelled").to_owned();
    round.cancel_deferred = true;
    abort(host, &mut round, &reason, now);
    if !end_aborted(host, &mut round, now) {
        host.llm_rounds.push(round);
    }
}

fn pump_round(host: &mut Host, id: RoundId, now: u64) {
    let Some(mut round) = host.llm_rounds.take(id) else {
        return;
    };
    sync_timeline(&host.bus, &host.rounds, &mut round);
    let cancelled = host.is_estopped()
        || host
            .round(id)
            .is_some_and(|state| state.cancel.cancelled())
        || round.turn.as_ref().is_some_and(Turn::cancelled);
    if cancelled && round.state != ModelState::Done {
        cancel_detached(host, round, now);
        return;
    }
    if round.owner_revoked(host.kernel()) {
        round.cancel_deferred = true;
        abort(host, &mut round, "trigger revoked", now);
        if !end_aborted(host, &mut round, now) {
            host.llm_rounds.push(round);
        }
        return;
    }
    match round.state {
        ModelState::Streaming => {
            // One bounded drain per round per step: a stream with a backlog
            // takes what its bounds allow, a stream with events takes at
            // least one, and a sealed instruction returns the batch at once so
            // that it reaches the device in this step.
            //
            // The time bound is measured from the call: read the drain's own
            // clock here, never the step's `now` (`docs/STREAM-DRAIN.md`,
            // section 5.2).
            let started = round.drain.now_us();
            let mut outcome = EventOutcome::default();
            let batch = {
                let ModelRound {
                    drain,
                    queue,
                    parser,
                    timeline,
                    text,
                    output,
                    stream_text,
                    first_token,
                    stream,
                    protocol,
                    id,
                    source: trigger,
                    config,
                    ..
                } = &mut round;
                let mut fields = EventFields {
                    parser,
                    timeline,
                    text,
                    output,
                    stream_text,
                    first_token,
                    stream: *stream,
                    protocol: *protocol,
                    id: *id,
                    trigger: *trigger,
                    config: config.clone(),
                };
                drain.drain(
                    queue,
                    |seq, event| handle_event(host, &mut fields, &mut outcome, seq, event, now),
                    DrainLimits::default(),
                    started,
                )
            };
            round.seq = round.drain.seq();
            if batch.budget_exceeded {
                // Typed scope/limit for the additive receipt on `round.aborted`.
                round.payload_budget_refusal = batch.budget_refusal;
            }
            if batch.terminal || batch.failed || batch.aborted || batch.closed {
                release_normal_payload_budget(host, &mut round);
            }
            if outcome.usage.is_some() {
                round.usage = outcome.usage.clone();
            }
            // What the batch sealed runs now, in sealing order, on the whole
            // round; what the batch reported ends the stream.
            let mut sealed = std::mem::take(&mut outcome.queued).into_iter();
            while let Some(queued) = sealed.next() {
                if host.stop_checkpoint(now) || host.is_estopped() {
                    // The parser can seal several commands in a single
                    // event. Account for the entire unexecuted suffix.
                    for item in std::iter::once(queued).chain(sealed) {
                        round.refuse(&item, "estopped before intent dispatch");
                    }
                    cancel_detached(host, round, now);
                    return;
                }
                intents::apply_stream(host, &mut round, queued, now);
            }
            if let Some(reason) = outcome.failure {
                abort(host, &mut round, &reason, now);
            } else if round.ended || outcome.completed {
                if let Err(error) = round.parser.finish() {
                    abort(host, &mut round, &format!("protocol error: {error}"), now);
                } else {
                    round.timeline.round_end_us = Some(now);
                    if let Some(state) = host.round_mut(round.id) {
                        state.phase = Phase::Draining;
                    }
                    round.state = ModelState::Draining;
                    host.checkpoint_clear_dispatches_round(round.id, Some("model_request"));
                }
            }
            if batch.closed && round.state == ModelState::Streaming {
                let reason: String = if batch.budget_exceeded {
                    format!("the model response exceeded the host-wide normal model accepted payload budget ({} bytes)", NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES)
                } else if batch.overflowed {
                    "the model transport event queue overflowed its bounded upstream capacity; the step response is incomplete".to_owned()
                } else {
                    "the transport closed without a terminal event".to_owned()
                };
                abort(host, &mut round, &reason, now);
            }
            // A barrier lets its successors through as soon as what came
            // before it settled, without waiting for the stream to end.
            release_barriers(host, &mut round, now);
            // A call answers while the stream is open: its receipt is the
            // call's tool result, and the effects that waited for it run.
            poll_calls(host, &mut round, now);
            intents::resume_effects(host, &mut round, now);
            dispatch_during_model_pump(host, now);
            sync_timeline(&host.bus, &host.rounds, &mut round);
            report_undispatched_rejections(host, &mut round, now);
            if host.is_estopped() {
                cancel_detached(host, round, now);
                return;
            }
        }
        ModelState::Draining => {
            if round.aborted.is_some() {
                if !end_aborted(host, &mut round, now) {
                    host.llm_rounds.push(round);
                }
                return;
            }
            release_barriers(host, &mut round, now);
            poll_calls(host, &mut round, now);
            intents::resume_effects(host, &mut round, now);
            dispatch_during_model_pump(host, now);
            sync_timeline(&host.bus, &host.rounds, &mut round);
            report_undispatched_rejections(host, &mut round, now);
            if host.is_estopped() {
                cancel_detached(host, round, now);
                return;
            }
            if round.may_collect()
                && round.pending_macros.is_empty()
                && round.settled(host.kernel())
            {
                collect(host, &mut round, now);
            }
        }
        ModelState::Committing => {
            #[cfg(feature = "sqlite")]
            if round
                .deferred
                .iter()
                .any(|queued| matches!(queued.intent.kind, IntentKind::Edit(_)))
            {
                let pending_point = round
                    .turn
                    .as_ref()
                    .and_then(|turn| turn.recipe.as_ref().map(|recipe| recipe.point.clone()));
                if let Some(point) = pending_point
                    && host.archive().is_wired()
                    && host.archive().node_of(&point).is_none()
                {
                    let since = *round.archive_wait_since.get_or_insert(now);
                    if now.saturating_sub(since) < super::ARCHIVE_WAIT_TIMEOUT_US
                        && host.archive().has_unwritten()
                    {
                        // The previous commit is still in the writer: keep this
                        // round's deferred Edit pending without blocking other
                        // rounds. `Host::drive` wakes us and restarts a failed
                        // writer; once the point is stamped we run the Edit.
                        host.llm_rounds.push(round);
                        return;
                    }
                }
            }
            if !round.deferred.is_empty() {
                let queued = std::mem::take(&mut round.deferred);
                let Some(mut turn) = round.turn.take() else {
                    abort(host, &mut round, "the collected turn is gone", now);
                    if !end_aborted(host, &mut round, now) {
                        host.llm_rounds.push(round);
                    }
                    return;
                };
                for item in queued {
                    intents::apply_turn(host, &mut round, &mut turn, &item, now);
                }
                round.turn = Some(turn);
            }
            // Resume pre-barrier work before letting the held tail run on
            // the same turn. A later Wait may need another collection.
            if (!round.after_deferred.is_empty() || round.barrier.is_some())
                && round.pending_calls.is_empty()
            {
                if reopen_stream(host, &mut round, now) {
                    round.state = ModelState::Draining;
                } else if round.barrier.is_some() {
                    abort(host, &mut round, "the kernel would not reopen the stream for a barrier", now);
                } else {
                    let queued = std::mem::take(&mut round.after_deferred);
                    for item in queued {
                        round.refuse(&item, "the kernel would not open a stream for this effect");
                    }
                }
            }
            poll_calls(host, &mut round, now);
            if round.state == ModelState::Committing
                && round.pending_calls.is_empty()
                && round.pending_macros.is_empty()
                && round.after_deferred.is_empty()
                && round.deferred.is_empty()
                && round.barrier.is_none()
                && round.held.is_empty()
            {
                report_undispatched_rejections(host, &mut round, now);
                if host.stop_checkpoint(now) || host.is_estopped() {
                    cancel_detached(host, round, now);
                    return;
                }
                commit(host, &mut round, now);
            }
        }
        ModelState::Done => {}
    }
    sync_timeline(&host.bus, &host.rounds, &mut round);
    report_undispatched_rejections(host, &mut round, now);
    emit_refusals(host, &mut round, now);
    if round.state != ModelState::Done {
        host.llm_rounds.push(round);
    }
}

/// Report the effects the kernel ended before the device bridge ever saw them.
///
/// The kernel queue may deny, skip, stale or cancel a waiting call without
/// returning a job to the bridge, so no bridge settlement exists for it. The
/// effect was queued (an `effect.queued` carries its id and op), and the round
/// may still commit, so the stream gets exactly one terminal
/// `effect.rejected` with the same `(round, effect_id)` and the reason. An
/// effect the bridge did dispatch is left to the bridge: it emits applied,
/// rejected or uncertain once, and this never invents an applied event.
fn report_undispatched_rejections(host: &mut Host, round: &mut ModelRound, now: u64) {
    // `dispatched_effects` and `settled_effects` are pump observations, not
    // the authority. A drive-tail dispatch happens after the last pump body
    // sync, and an embedder may drain bridge receipts with public
    // `Host::poll_device(now)` without a `host.step`, so neither set may yet
    // reflect them when cancellation enters here directly. Refresh both from
    // the bridge's emitted events before deciding whether a helper rejection
    // is still missing: a dispatched effect whose bridge terminal already
    // happened must be left to that single terminal.
    sync_timeline(&host.bus, &host.rounds, round);
    for call in &round.calls {
        let effect_id = call.effect_id;
        if round.settled_effects.contains(&effect_id) || round.dispatched_effects.contains(&effect_id) {
            continue;
        }
        // A short event ring may have evicted both the dispatch and its
        // terminal. A reported job never needs a synthetic rejection.
        let Some(status) = host.kernel().unreported_status(round.stream, call.id) else {
            continue;
        };
        let stale = status == crate::tools::Status::Stale;
        let reason: String = match status {
            crate::tools::Status::Denied => "denied before dispatch: permission was withdrawn or the call was fenced".to_owned(),
            crate::tools::Status::Skipped => "skipped before dispatch: a dependency did not succeed".to_owned(),
            crate::tools::Status::Stale => "stale before dispatch: the effect missed its freshness window".to_owned(),
            crate::tools::Status::Cancelled => "cancelled before dispatch: the round was aborted".to_owned(),
            crate::tools::Status::ConditionFailed => match host.kernel().guard_refusal(round.stream, call.id) {
                Some(detail) => format!("refused before dispatch: final guard did not hold: {detail}"),
                None => "refused before dispatch: a final guard did not hold".to_owned(),
            },
            _ => continue,
        };
        host.bus.emit(
            now,
            EventKind::EffectRejected,
            Some(round.source),
            Some(round.id.get()),
            json!({"effect_id": effect_id, "op": call.op, "reason": reason}),
        );
        // This helper is the round's only settlement authority for a call the
        // bridge never received. Count the rejection in the same place that
        // emits its terminal, so a later round.finished/round.aborted snapshot
        // agrees with the event. The settled/dispatched guards above keep this
        // exactly once across repeated pump passes and bridge-settled effects.
        if let Some(state) = host.round_mut(round.id) {
            state.ledger.rejected += 1;
        }
        round.settled_effects.insert(effect_id);
        if stale {
            round.stale_actions = round.stale_actions.saturating_add(1);
        }
    }
}

/// Observe every intent the host refused since the last pass.
pub(crate) fn emit_refusals(host: &Host, round: &mut ModelRound, now: u64) {
    for (seq, op, reason) in std::mem::take(&mut round.refusals) {
        host.bus.emit(
            now,
            EventKind::Other("intent.refused".to_owned()),
            Some(round.source),
            Some(round.id.get()),
            json!({"seq": seq, "op": op, "reason": reason}),
        );
    }
}

/// The fields of a round one transport event touches. The drain borrows the
/// round's queue and its own state mutably while it calls the sink, so the
/// sink works on these instead of on the whole round.
struct EventFields<'a> {
    parser: &'a mut Parser,
    timeline: &'a mut crate::timing::RoundTimeline,
    text: &'a mut Vec<String>,
    output: &'a mut Vec<Value>,
    stream_text: &'a mut StreamText,
    first_token: &'a mut bool,
    stream: Stream,
    protocol: Protocol,
    id: RoundId,
    trigger: Handle,
    config: Option<Arc<TriggerConfig>>,
}

/// What a drained batch sealed and reported. The intents run on the whole
/// round once the drain returned.
#[derive(Default)]
struct EventOutcome {
    /// Intents the batch sealed, in sealing order.
    queued: Vec<Queued>,
    /// Why the stream has to be aborted, once it has to.
    failure: Option<String>,
    /// The transport reported the end of the stream.
    completed: bool,
    /// The provider's usage object from the terminal receipt, when present.
    usage: Option<Value>,
}

/// One transport event: first token, parse, the intents it seals, terminal
/// handling. `seq` is the ordinal the drain gave the event in this stream.
fn handle_event(
    host: &mut Host,
    fields: &mut EventFields<'_>,
    outcome: &mut EventOutcome,
    seq: u64,
    event: TransportEvent,
    now: u64,
) -> Signal {
    if fields.timeline.first_byte_us.is_none() {
        fields.timeline.first_byte_us = Some(now);
    }
    if let TransportEvent::Completed { usage } = &event {
        outcome.usage = usage.clone();
    }
    match event {
        TransportEvent::Cancelled => {
            outcome.failure = Some("the request was cancelled".to_owned());
            Signal::Aborted
        }
        TransportEvent::Failed { error } => {
            outcome.failure = Some(format!("transport failed: {error}"));
            Signal::Failed
        }
        other => {
            let free_text = fields.config.as_ref().is_none_or(|c| c.output.free_text);
            let mapped = map_event(&other);
            let output = !matches!(
                other,
                TransportEvent::ReasoningDelta(_)
                    | TransportEvent::Other { .. }
                    | TransportEvent::Completed { .. }
                    | TransportEvent::Failed { .. }
                    | TransportEvent::Cancelled
            );
            if output && !*fields.first_token {
                *fields.first_token = true;
                let _ = host.kernel_mut().first_token(fields.stream, now);
                fields.timeline.first_token_us = Some(now);
                host.bus.emit(
                    now,
                    EventKind::RoundFirstToken,
                    Some(fields.trigger),
                    Some(fields.id.get()),
                    json!({}),
                );
            }
            if let TransportEvent::ItemAdded(item) = &other
                && let Some(reply) = host.round_mut(fields.id).and_then(|s| s.text_reply.as_mut())
            {
                reply.added(item, !fields.output.is_empty());
            }
            if let TransportEvent::TextDelta(text) = &other {
                match fields.protocol {
                    Protocol::Functions => {
                        if free_text {
                            fields.stream_text.push_free(fields.output, fields.text, text);
                        }
                    }
                    _ => {
                        fields.stream_text.push(fields.output, text);
                    }
                }
            }
            let step = fields.parser.feed(seq, &mapped);
            let intents = step.intents();
            let call_id = remember_output_item(
                fields.output,
                fields.parser,
                mapped,
                !intents.is_empty(),
                free_text,
            );
            let first = intents.first().map(|intent| intent.seq);
            for intent in intents {
                if fields.timeline.first_intent_us.is_none() {
                    fields.timeline.first_intent_us = Some(now);
                }
                outcome.queued.push(Queued {
                    intent: intent.clone(),
                    call_id: call_id.clone(),
                });
            }
            if let Some(error) = step.error() {
                // What was sealed before the error still runs.
                outcome.failure = Some(format!("protocol error: {error}"));
                return Signal::Failed;
            }
            if matches!(other, TransportEvent::Completed { .. }) {
                outcome.completed = true;
                return Signal::Terminal;
            }
            if let Some(first) = first {
                let mut sealed = DrainSealed::new(seq, first).with_intents(intents.len());
                if let Some(call_id) = call_id {
                    sealed = sealed.with_call_id(call_id);
                }
                return Signal::Sealed(sealed);
            }
            Signal::Continue
        }
    }
}

fn push_function_result(output: &mut Vec<Value>, call_id: &str, value: Value) {
    output.push(json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": value.to_string(),
    }));
}

/// Collect once per stream while kernel statuses are still available. Device
/// receipts take precedence over the coarser dependency status. The event bus
/// can roll over and a round-wide ledger cannot identify the uncertain call.
fn collect_function_results(host: &mut Host, round: &mut ModelRound) {
    use crate::{checkpoint::DeviceOutcome, tools::Status};
    let Some(state) = host.round_mut(round.id) else {
        return;
    };
    if state.function_effects.is_empty() {
        return;
    }
    let functions = std::mem::take(&mut state.function_effects);
    for call in &round.calls {
        let Some(function) = functions.get(&call.effect_id) else {
            continue;
        };
        let (status, succeeded) = match function.device {
            Some(DeviceOutcome::Applied) => ("applied", true),
            Some(DeviceOutcome::Rejected) => ("rejected", false),
            Some(DeviceOutcome::Uncertain | DeviceOutcome::Pending | DeviceOutcome::Possible) => {
                ("uncertain", false)
            }
            None => match host.kernel().status(round.stream, call.id) {
                Some(Status::Success) => ("applied", true),
                Some(Status::ConditionFailed) => ("condition_failed", false),
                Some(Status::Stale) => ("stale", false),
                Some(Status::Denied) => ("denied", false),
                Some(Status::Skipped) => ("skipped", false),
                Some(Status::Cancelled) => ("cancelled", false),
                Some(Status::Failed) => ("rejected", false),
                Some(Status::Waiting | Status::Running) | None => ("uncertain", false),
            },
        };
        // A deferred dependency can reopen this round on a fresh stream,
        // where the previous kernel call ids no longer exist.
        round.outcomes.insert(call.seq, succeeded);
        push_function_result(&mut round.output, &function.call_id, json!({"status": status}));
    }
}

/// Hand the kernel stream back and take the turn.
fn collect(host: &mut Host, round: &mut ModelRound, now: u64) {
    if let Err(error) = host.kernel_mut().close_stream(round.stream, now) {
        abort(host, round, &format!("the stream could not be closed: {error:?}"), now);
        return;
    }
    collect_function_results(host, round);
    let mut window = std::mem::replace(&mut host.window, crate::timing::Window::new(1));
    let collected = host.kernel_mut().collect_stream(round.stream, &mut window);
    host.window = window;
    match collected {
        Ok(Some(turn)) => {
            host.capture_model_round_text(round);
            round.turn = Some(turn);
            round.state = ModelState::Committing;
            if let Some(state) = host.round_mut(round.id) {
                state.phase = Phase::Committing;
            }
        }
        Ok(None) => {
            host.capture_model_round_failure(round);
            round.state = ModelState::Done;
            let reason = round
                .aborted
                .clone()
                .unwrap_or_else(|| "the stream was aborted".to_owned());
            host.fail_round(round.id, &reason, now);
        }
        Err(error) => {
            abort(host, round, &format!("the stream could not be collected: {error:?}"), now);
        }
    }
}

/// Poll the calls this round waits for. A call that was cancelled or timed out
/// becomes an error receipt; the round never waits forever. The reply is
/// polled against the caller's turn: the round holds it at the committing
/// phase, and takes it out of the open stream otherwise.
fn poll_calls(host: &mut Host, round: &mut ModelRound, now: u64) {
    if round.pending_calls.is_empty() {
        return;
    }
    let taken = if round.turn.is_none() {
        match host.kernel_mut().take_stream_turn(round.stream) {
            Ok(turn) => Some(turn),
            // The stream is gone or already taken: the calls end with the
            // round, which reports them.
            Err(_) => return,
        }
    } else {
        None
    };
    let mut pending = std::mem::take(&mut round.pending_calls);
    pending.retain(|call| {
        let Some(turn) = round.turn.as_ref().or(taken.as_ref()) else {
            return true;
        };
        match call.reply.poll_with_failure(host.kernel(), turn) {
            Ok(Poll::Returned(value)) => {
                round.tool_result(&call.queued, value);
            }
            Err(failure)
                if matches!(&call.queued.intent.kind, IntentKind::Effect(effect)
                    if matches!(effect.op, Op::Any | Op::Track)) =>
            {
                let (status, reason) = match failure {
                    DeviceFailure::Rejected => ("rejected", "the device rejected the action"),
                    DeviceFailure::Uncertain => (
                        "uncertain",
                        "the device outcome is uncertain, do not replay the action",
                    ),
                };
                round.refuse_receipt(
                    &call.queued,
                    reason,
                    json!({"status": status, "error": reason}),
                );
            }
            Ok(Poll::Cancelled) | Err(_) => {
                round.refuse(&call.queued, "the call was cancelled before it answered");
            }
            Ok(Poll::Pending) if call.deadline.is_some_and(|at| now >= at) => {
                round.refuse(&call.queued, "the call did not answer in time");
            }
            Ok(Poll::Pending) => return true,
        }
        false
    });
    round.pending_calls = pending;
    if let Some(turn) = taken {
        intents::give_back(host, round, turn, now);
    }
}

/// Pair completed searches before publication. Never copy provider-supplied
/// definitions into a trusted loading record or start another inference.
fn pair_searches(kernel: &crate::Kernel, turn: &Turn, items: &mut Vec<Value>) -> Result<(), &'static str> {
    match items.iter().filter(|item| item["type"] == "tool_search_call").count() {
        0 => return Ok(()),
        1..=16 => {}
        _ => return Err("too many client tool searches in one round"),
    }
    let mut ids = BTreeSet::new();
    for item in items.iter().filter(|item| item["type"] == "function_call") {
        if let Some(id) = item["call_id"].as_str() {
            ids.insert(id.to_owned());
        }
    }
    let mut paired = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        if item["type"] != "tool_search_call" {
            paired.push(item);
            continue;
        }
        let id = item["call_id"].as_str().filter(|s| !s.trim().is_empty() && s.len() <= 512)
            .ok_or("invalid tool search id")?;
        let query = item["arguments"]["query"].as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 1024)
            .ok_or("invalid tool search query")?;
        if item["execution"] != "client" || !ids.insert(id.to_owned()) {
            return Err("invalid or duplicate client tool search");
        }
        let tools = kernel.search_tail(turn, query).ok_or("client tool search is not enabled")?;
        paired.push(json!({"type":"tool_search_call","call_id":id,"execution":"client",
                           "arguments":{"query":query}}));
        paired.push(json!({"type":"tool_search_output","call_id":id,"execution":"client","tools":tools}));
    }
    *items = paired;
    Ok(())
}

/// Commit the branch and return the turn with its lifecycle decision.
fn commit(host: &mut Host, round: &mut ModelRound, now: u64) {
    if let Some(reason) = round.archive_conflict.take() {
        abort(host, round, &format!("archive edit conflict: {reason}"), now);
        return;
    }
    // General commit-base CAS for every model round (not only rounds that
    // carry an Edit): a round whose prefix base is no longer the current
    // archive head or an ancestor of it is stale. Check before the kernel
    // branch exists and while the collected turn is still in `round.turn`,
    // so aborting leaves no unpublished commit and no lost stream.
    let follow = round
        .config
        .as_ref()
        .is_none_or(|config| config.context.follow);
    #[cfg(feature = "sqlite")]
    if host.archive().is_wired() {
        let head_changed =
            host.archive().head_version(Some(round.source)) != round.archive_head_version;
        let edit_changed =
            host.archive().edit_epoch(Some(round.source)) != round.archive_edit_epoch;
        if head_changed || edit_changed {
            let conflict = round
                .turn
                .as_ref()
                .and_then(|turn| turn.recipe.as_ref())
                .and_then(|recipe| {
                    host.archive()
                        .commit_conflict(Some(round.source), &recipe.point)
                });
            if let Some(reason) = conflict {
                abort(host, round, &format!("archive commit conflict: {reason}"), now);
                return;
            }
            // An edit-barrier change (model Edit, host context.edit, save,
            // explicit set_head, recovery restore) requires EXACT equality
            // with the selected current head. Ancestry alone is insufficient:
            // set_head(Some(trigger), descendant) must not let a pre-barrier
            // ordinary round branch from the descendant's ancestor and
            // overwrite the selected head. An editing round itself passes
            // because archive_edit/rebase_turn made its recipe point equal to
            // the mapped Head::Node.
            if edit_changed {
                let exact = round
                    .turn
                    .as_ref()
                    .and_then(|turn| turn.recipe.as_ref())
                    .is_some_and(|recipe| {
                        host.archive()
                            .head_matches_exact(Some(round.source), &recipe.point)
                    });
                if !exact {
                    abort(
                        host,
                        round,
                        "archive commit conflict: stale archive commit: base point is not the exact current edited head",
                        now,
                    );
                    return;
                }
            }
            // Ordinary follow=true conversation rounds must also commit only
            // from the EXACT current mapped head once any commit moved it while
            // this round was in flight. Ancestry alone would let a late round
            // whose old base is an ancestor of the winner create a sibling
            // branch and replace the winner's mapped head. No delta is rebased
            // or fused: this round's actual request base is stale, so it fails
            // closed before turn.take()/commit_branch/retarget/effects.
            if follow && !edit_changed {
                let exact = round
                    .turn
                    .as_ref()
                    .and_then(|turn| turn.recipe.as_ref())
                    .is_some_and(|recipe| {
                        host.archive()
                            .head_matches_exact(Some(round.source), &recipe.point)
                    });
                if !exact {
                    abort(
                        host,
                        round,
                        "archive commit conflict: stale archive commit: follow=true base point is not the exact current archive head",
                        now,
                    );
                    return;
                }
            }
        }
    }
    // A writer wake must pass the same head and edit checks as the initial
    // handoff. Never pair, materialize, enqueue or dispatch a second time.
    #[cfg(feature = "sqlite")]
    if round.pending_publication.is_some() {
        publish_when_stored(host, round, follow, now);
        return;
    }
    // Archive backpressure is a temporary condition, not a failed commit.
    // Preflight it here, after stale-edit/head conflict checks and before any
    // destructive step (pair_searches, turn.take, suffix/output take,
    // materialize or kernel commit_branch). A full healthy writer leaves the
    // whole round pending in Committing so a later step retries exactly once;
    // nothing is consumed, aborted, reported committed or mapped to a head.
    // The writer completion notifier wakes the host when room appears; the
    // blocked flag makes can_advance false so next_wake_us does not offer
    // now+1 busy-spin retries. A failed/stopped writer is named explicitly by
    // commit_ready and keeps the existing terminal error path.
    #[cfg(feature = "sqlite")]
    if host.archive().is_wired() {
        if host.archive().commit_backpressure() {
            round.archive_backpressure = true;
            return;
        }
        round.archive_backpressure = false;
        if let Err(error) = host.archive().commit_ready() {
            let reason = format!("archive commit failed: {error}");
            abort(host, round, &reason, now);
            return;
        }
    }

    if let Some(turn) = round.turn.as_ref()
        && let Err(reason) = pair_searches(host.kernel(), turn, &mut round.output)
    {
        abort(host, round, reason, now);
        return;
    }
    let Some(mut turn) = round.turn.take() else {
        round.state = ModelState::Done;
        return;
    };
    let mut delta: Vec<Arc<Value>> = Vec::new();
    if let Some(suffix) = round.suffix.take() {
        // History owns immutable materialized messages. An identical image-only
        // suffix may reuse the exact frozen Arc from the host's bounded cache;
        // mixed suffixes and ephemeral-view omissions keep the original fresh
        // materialization path. Neither history nor the outgoing request is
        // ever mutated, and archive serialization reads the same owned JSON.
        if let Some(value) = suffix.materialize_shared(&mut host.suffix_cache) {
            delta.push(value);
        }
    }
    let output_count = round.output.len();
    delta.extend(std::mem::take(&mut round.output).into_iter().map(Arc::new));
    #[cfg(feature = "sqlite")]
    if host.archive().is_wired()
        && let Err(error) = host.archive().commit_ready()
    {
        // Preflight before the kernel branch is created: a stopped writer or a
        // full bounded queue ends this round explicitly instead of pretending
        // the branch was archived.
        let reason = format!("archive commit failed: {error}");
        round.turn = Some(turn);
        abort(host, round, &reason, now);
        return;
    }
    // Two-phase staged commit: branch construction must not activate deferred
    // children yet. An archive handoff refusal below returns the still-staged
    // turn to abort/fail_round, whose complete(None) retires awaiting children;
    // only a point the host accepted may become their next recipe prefix.
    let branch = host.kernel_mut().commit_branch_deferred_shared(&mut turn, delta);
    #[cfg(feature = "sqlite")]
    if let Some(point) = branch.clone() {
        if host.checkpoint.is_some() && (follow || turn.staged) {
            let queued = host.archive().enqueue_commit(&point);
            round.turn = Some(turn);
            if let Err(error) = queued {
                abort(host, round, &format!("archive commit failed: {error}"), now);
                return;
            }
            round.pending_publication = Some(PendingPublication {
                point,
                output_count,
                deadline: now.saturating_add(super::ARCHIVE_WAIT_TIMEOUT_US),
            });
            publish_when_stored(host, round, follow, now);
            return;
        }
        // Archive the committed point asynchronously. Its node id becomes
        // known once the writer catches up; SQL rounds wait non-blockingly.
        if let Err(error) = host.archive().commit(Some(round.source), point.clone()) {
            // A race after preflight (writer stopped/disconnected between the
            // check and the handoff): do not emit RoundCommitted or retarget the
            // prefix. The round ends as an explicit archive failure.
            let reason = format!("archive commit failed: {error}");
            round.turn = Some(turn);
            abort(host, round, &reason, now);
            return;
        }
    }
    finish_commit(host, round, turn, branch, output_count, follow, now);
}

#[cfg(feature = "sqlite")]
fn publish_when_stored(host: &mut Host, round: &mut ModelRound, follow: bool, now: u64) {
    let Some(PendingPublication { point, deadline, .. }) = &round.pending_publication else { return; };
    if !host.kernel().permits(round.source, crate::Rights::COMMIT) {
        abort(host, round, "commit revoked while waiting for archive", now);
        return;
    }
    if host.archive().node_of(point).is_none() {
        if now >= *deadline {
            abort(host, round, "archive commit visibility timed out", now);
        }
        return;
    }
    let PendingPublication { point, output_count, .. } = round.pending_publication.take().unwrap();
    let turn = round.turn.take().expect("pending publication retains its turn");
    host.archive().publish_commit(Some(round.source), point.clone());
    finish_commit(host, round, turn, Some(point), output_count, follow, now);
}

fn finish_commit(
    host: &mut Host,
    round: &mut ModelRound,
    mut turn: Turn,
    branch: Option<Arc<crate::prompt::CachePoint>>,
    output_count: usize,
    follow: bool,
    now: u64,
) {
    #[cfg(feature = "sqlite")]
    if let Some(point) = branch.as_ref() {
        host.observe_sql_commit(point);
    }
    // The archive accepted the point (or no archive is wired): now activate
    // any deferred `new`/`sleep` children against that exact point.
    if let Some(point) = branch.as_ref() {
        host.kernel_mut().activate_staged_children(&mut turn, point);
    }
    if let Some(point) = branch.clone()
        && follow
    {
        // Rewind from the actual request base, even if the head moved while
        // this round waited for its immutable point to become visible.
        let base_point = turn.recipe.as_ref().map(|recipe| recipe.point.clone());
        // `context.rewind_after`: after that many commits the following branch
        // returns to the prefix the cycle started from instead of following
        // the newest commit. The committed branch itself stays archived and
        // immutable; only the next prefix changes.
        let mut next_node = None;
        let mut next = match (
            round.config.as_ref().and_then(|config| config.context.rewind_after),
            base_point,
        ) {
            (Some(turns), Some(base)) => {
                let selected = host.rewind_next(round.source, base, point.clone(), turns);
                if !Arc::ptr_eq(&selected, &point) {
                    // A rewind chooses this cycle's ancestor, not a descendant
                    // whose origin retarget_prompt can infer. Keep the fired
                    // recipe's provenance so the next request rechecks Read.
                    next_node = turn.recipe.as_ref().and_then(|recipe| recipe.anchor_node);
                }
                selected
            }
            _ => point,
        };
        // `context.edit` transforms the prefix the next round starts from into
        // a new immutable node; the committed branch and its parent are not
        // rewritten. An edit that does not apply leaves the prefix unedited and
        // is reported with `context.edit.refused`.
        if let Some(config) = round.config.as_ref()
            && !config.context.edit.is_empty()
            && let Some((edited, node)) =
                edited_context_point(host, round.source, &next, &config.context.edit, now)
        {
            next = edited;
            next_node = node;
        }
        let moved = match next_node {
            Some(node) => host
                .kernel_mut()
                .retarget_prompt_from(round.source, next, Some(node)),
            None => host.kernel_mut().retarget_prompt(round.source, next),
        };
        let _ = moved;
    }
    let cached_tokens = cache_hit_tokens(round.usage.as_ref());
    let reported_tokens = |field: &str, alias: &str| {
        let usage = round.usage.as_ref()?;
        usage.get(field).or_else(|| usage.get(alias))?.as_u64()
    };
    // The commit reports effects that actually reached the bridge (or host
    // output), never calls that were queued but skipped before dispatch.
    // Delegated clicks have their own child ledger. The fallback counts
    // only direct submissions, which each received a local effect id.
    let (submitted_effects, effect_ledger) = host.round(round.id).map_or_else(
        || (
            round.next_effect_id,
            EffectLedger { queued: round.next_effect_id, dispatched: round.next_effect_id, ..Default::default() },
        ),
        |state| (state.ledger.dispatched, state.audit_effect_ledger()),
    );
    let mut committed_data = json!({
        "branch": branch.is_some(),
        "effects": submitted_effects,
        "renew": round.renew || turn.renew_requested,
        "input_tokens": reported_tokens("input_tokens", "prompt_tokens"),
        "output_tokens": reported_tokens("output_tokens", "completion_tokens"),
        "cache_hit_tokens": cached_tokens,
        "cache_receipt": cached_tokens.is_some(),
    });
    effect_ledger.attach_to(&mut committed_data);
    if let Some(state) = host.round(round.id) {
        state.attach_attribution(&mut committed_data);
    }
    let text = &round.stream_text;
    if branch.is_some() && text.original_bytes() > 0 {
        committed_data["stream_text"] = json!({
            "original_bytes": text.original_bytes(),
            "retained_bytes": text.retained_bytes(),
            "truncated": text.truncated(),
        });
    }
    host.bus.emit(
        now,
        EventKind::RoundCommitted,
        Some(round.source),
        Some(round.id.get()),
        committed_data,
    );
    let decision = if round.renew || turn.renew_requested {
        Decision::Renew
    } else {
        Decision::Silent
    };
    let accounting = host
        .round(round.id)
        .map(|state| TimelineAccounting {
            fired_us: state.fired_us,
            opportunity_us: state.opportunity_us,
            evidence_us: state.evidence_us,
            evidence_deadline_us: state.evidence_deadline_us,
            action_deadline_us: state.action_deadline_us(),
            stale_actions: u64::from(round.stale_actions),
        })
        .unwrap_or_default();
    let mut timeline_event = timeline_json(&round.timeline, turn.profile(), &accounting);
    let network_us = round.cancel.direct_connection().map(|(duration, tls)| {
        let trips = if tls { host.latency.config().handshake_round_trips.get() } else { 1 };
        let estimate = duration.div_ceil(u64::from(trips));
        timeline_event["direct_connect_us"] = json!(duration);
        timeline_event["assumed_handshake_rtts"] = json!(trips);
        timeline_event["net_rtt_estimate_us"] = json!(estimate);
        estimate
    });
    let recorded = host.latency.record_with_network(&round.bucket, &round.timeline, network_us);
    host.note_view_outcome(round.source, round.view_attempts, round.pure_view);
    emit_refusals(host, round, now);
    host.bus.emit(
        now,
        EventKind::Other("round.timeline".to_owned()),
        Some(round.source),
        Some(round.id.get()),
        timeline_event,
    );
    if let Some(state) = host.round_mut(round.id) {
        if let Some(reply) = state.text_reply.take() {
            reply.publish(round, branch.as_deref(), output_count);
        }
        state.turn = Some(turn);
        state.renew = decision == Decision::Renew;
        state.timeline = round.timeline;
    }
    let _ = recorded;
    round.state = ModelState::Done;
    host.finish_round(round.id, decision, now);
}

/// Apply `context.edit` operations to a flat item list: counts are positive
/// units of the original list sharing one zero-based cursor; an `Edit(n, text)`
/// replaces n units with one user message; the tail after the last operation
/// is kept. Returns None when an operation runs past the list.
fn apply_context_edits(
    items: &[Value],
    ops: &[crate::contract::config::EditOp],
) -> Option<Vec<Value>> {
    use crate::contract::config::EditOp;
    let mut cursor = 0usize;
    let mut out = Vec::with_capacity(items.len());
    for op in ops {
        let n = usize::try_from(op.count()).ok()?;
        if n == 0 || cursor.checked_add(n)? > items.len() {
            return None;
        }
        match op {
            EditOp::Keep(_) => out.extend(items[cursor..cursor + n].iter().cloned()),
            EditOp::Delete(_) => {}
            EditOp::Edit(_, text) => out.push(json!({"role": "user", "content": text})),
        }
        cursor += n;
    }
    out.extend(items[cursor..].iter().cloned());
    Some(out)
}

/// Derive the next prefix from `point` under `context.edit`: a new immutable
/// point; the source point is never modified. With an archive wired the edit is
/// published as an immutable archive node for the host root on the node the
/// prefix was archived under, and the Trigger's mapped head moves to it; the
/// source node and its parent stay unchanged. Without an archive only the
/// in-memory prefix changes. A refused edit leaves the prefix intact.
fn edited_context_point(
    host: &mut Host,
    source: Handle,
    point: &Arc<crate::prompt::CachePoint>,
    ops: &[crate::contract::config::EditOp],
    now: u64,
) -> Option<(Arc<crate::prompt::CachePoint>, Option<i64>)> {
    let items: Vec<Value> = point.items().cloned().collect();
    let Some(edited) = apply_context_edits(&items, ops) else {
        host.bus.emit(
            now,
            EventKind::Other("context.edit.refused".to_owned()),
            Some(source),
            None,
            json!({"reason": "the edit runs past the end of the committed prefix"}),
        );
        return None;
    };
    #[cfg(feature = "sqlite")]
    if host.archive().is_wired() {
        use crate::archive_host::{EditOp as ArchiveEditOp, RoundRef};
        drop(edited); // The archive validates its own splice against the stored prefix.
        // The round's commit is handed to the archive writer asynchronously;
        // a bounded wait lets the new branch node become visible so the edit
        // can hang under it. A writer that is slow or failed is reported, not
        // waited on forever.
        if host.archive().node_of(point).is_none() {
            let _ = host.archive().await_writes(std::time::Duration::from_millis(50));
        }
        if let Some(node) = host.archive().node_of(point) {
            let archive_ops: Vec<ArchiveEditOp> = ops
                .iter()
                .map(|op| match op {
                    crate::contract::config::EditOp::Keep(n) => ArchiveEditOp::Keep(*n),
                    crate::contract::config::EditOp::Delete(n) => ArchiveEditOp::Delete(*n),
                    crate::contract::config::EditOp::Edit(n, text) => {
                        ArchiveEditOp::Edit(*n, text.clone())
                    }
                })
                .collect();
            match host.archive_mut().edit(&RoundRef::host(node), &archive_ops) {
                Ok(outcome) => {
                    let _ = host.archive_mut().set_head(Some(source), outcome.node);
                    return Some((outcome.prefix, Some(outcome.node)));
                }
                Err(error) => {
                    host.bus.emit(
                        now,
                        EventKind::Other("context.edit.refused".to_owned()),
                        Some(source),
                        None,
                        json!({"reason": format!("the archive refused the context edit: {error}")}),
                    );
                    return None;
                }
            }
        }
        host.bus.emit(
            now,
            EventKind::Other("context.edit.refused".to_owned()),
            Some(source),
            None,
            json!({"reason": "the committed prefix is not visible in the archive yet"}),
        );
        return None;
    }
    // Without an archive the edit is a purely derived immutable point: the
    // committed prefix it was derived from stays untouched.
    if !crate::prompt::has_complete_tool_pairs(&edited) {
        host.bus.emit(
            now,
            EventKind::Other("context.edit.refused".to_owned()),
            Some(source),
            None,
            json!({"reason": "the edited prefix contains an unpaired tool call or result"}),
        );
        return None;
    }
    crate::prompt::CachePoint::committed(edited, point.core.as_ref().clone(), point.protocol)
        .map(|point| (point, None))
}

/// Cached input tokens only when the provider's own usage receipt carries
/// them. Local prefix equality is never evidence of a provider cache hit.
fn cache_hit_tokens(usage: Option<&Value>) -> Option<u64> {
    let usage = usage?;
    usage["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| usage["prompt_tokens_details"]["cached_tokens"].as_u64())
        .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| usage["cached_tokens"].as_u64())
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TimelineAccounting {
    pub fired_us: u64,
    pub opportunity_us: u64,
    pub evidence_us: Option<u64>,
    pub evidence_deadline_us: Option<u64>,
    pub action_deadline_us: Option<u64>,
    pub stale_actions: u64,
}

/// The stages this executor observed, for the panel and for tests. The older
/// `ttfa_us` and `ttfa_overrun_us` remain the provider-stage (sent→action)
/// compatibility fields; the contract opportunity metric is additive.
fn timeline_json(
    timeline: &crate::timing::RoundTimeline,
    profile: crate::inference::Profile,
    accounting: &TimelineAccounting,
) -> Value {
    let mut event = json!({
        "capture_start_us": timeline.capture_start_us,
        "capture_end_us": timeline.capture_end_us,
        "input_ready_us": timeline.input_ready_us,
        "sent_us": timeline.sent_us,
        "first_byte_us": timeline.first_byte_us,
        "first_token_us": timeline.first_token_us,
        "first_intent_us": timeline.first_intent_us,
        "first_action_us": timeline.first_action_us,
        "commit_start_us": timeline.commit_start_us,
        "commit_end_us": timeline.commit_end_us,
        "receipt_us": timeline.receipt_us,
        "round_end_us": timeline.round_end_us,
        "opportunity_us": accounting.opportunity_us,
        "admission_wait_us": accounting.fired_us.saturating_sub(accounting.opportunity_us),
        "evidence_us": accounting.evidence_us,
        "evidence_deadline_us": accounting.evidence_deadline_us,
        "action_deadline_us": accounting.action_deadline_us,
        "stale_actions": accounting.stale_actions,
    });
    if let Some(elapsed) = timeline.sent_us
        .and_then(|sent| sent.checked_sub(accounting.fired_us))
    {
        event["assemble_us"] = json!(elapsed);
    }
    if let Some(elapsed) = timeline
        .first_action_us
        .and_then(|action| action.checked_sub(accounting.opportunity_us))
    {
        event["opportunity_ttfa_us"] = json!(elapsed);
        if let Some(target) = profile.target_ms {
            let target_us = u64::from(target.get()) * 1_000;
            event["opportunity_overrun_us"] = json!(elapsed.saturating_sub(target_us));
        }
    }
    if let Some(target) = profile.target_ms {
        let target_us = u64::from(target.get()) * 1_000;
        event["target_ttfa_ms"] = json!(target);
        if let Some(elapsed) = timeline.sent_us.zip(timeline.first_action_us)
            .and_then(|(sent, action)| action.checked_sub(sent))
        {
            event["ttfa_overrun_us"] = json!(elapsed.saturating_sub(target_us));
        }
    }
    event
}

/// Stop the round: cancel the transport and withdraw **this round's** device
/// work — its unstarted acts and the inputs it holds. Another round's effects
/// and held inputs are left alone; only a host emergency stop withdraws
/// everything.
pub(super) fn release_normal_payload_budget(host: &mut Host, round: &mut ModelRound) {
    let reserved = round.queue.take_budget_reserved();
    if reserved > 0 {
        // The pool and the Host total are returned together, once: the source
        // has already taken its reservation above.
        host.payload_budget.release(PayloadPool::Normal, reserved);
    }
}

fn abort(host: &mut Host, round: &mut ModelRound, reason: &str, now: u64) {
    // Every abort (transport Failed/Cancelled, timeout, revoke/cancel, upstream
    // overflow/budget refusal, parse/protocol failure, cleanup) releases this
    // stream's accepted-payload reservation exactly once. Success terminal
    // drains release in pump_round before state transitions; repeated abort or
    // later end_aborted sees zero and never subtracts twice.
    release_normal_payload_budget(host, round);
    if round.aborted.is_some() {
        return;
    }
    round.aborted = Some(reason.to_owned());
    round.cancel.cancel();
    super::macro_host::cancel_round(host, round.id, reason, now);
    host.bridge_mut().cancel_pending_for(round.stream);
    host.bridge_mut().release_for(Some(round.id), now);
    host.bus.emit(
        now,
        EventKind::Other("round.cancelling".to_owned()),
        Some(round.source),
        Some(round.id.get()),
        json!({"reason": reason}),
    );
    round.state = ModelState::Draining;
}

/// An aborted round ends as failed once its effects settled; nothing that
/// already happened is replayed. The management intents the model sealed
/// before the break still run, in sealing order: they are complete tool calls
/// and must not vanish with the stream.
fn end_aborted(host: &mut Host, round: &mut ModelRound, now: u64) -> bool {
    let reason = round
        .aborted
        .clone()
        .unwrap_or_else(|| "the round was cancelled".to_owned());
    emit_refusals(host, round, now);
    // Device work that already started still has to settle.
    if round.calls.iter().any(|call| {
        matches!(
            host.kernel().status(round.stream, call.id),
            Some(crate::tools::Status::Running)
        )
    }) {
        return false;
    }
    let waiting = round.calls.iter().any(|call| {
        matches!(
            host.kernel().status(round.stream, call.id),
            Some(crate::tools::Status::Waiting)
        )
    });
    // Calls the kernel already ended without a bridge dispatch (denied,
    // skipped, stale or guard-refused) must be reported while the kernel
    // stream is still looked up in the round table. `collect_stream` below
    // removes it, after which a status lookup would silently return None.
    report_undispatched_rejections(host, round, now);
    let mut turn = round.turn.take();
    if turn.is_none() && !waiting {
        // No undelivered ticket: the stream closes and the turn comes back.
        if host.kernel_mut().close_stream(round.stream, now).is_ok() {
            let mut window = std::mem::replace(&mut host.window, crate::timing::Window::new(1));
            if let Ok(Some(collected)) = host.kernel_mut().collect_stream(round.stream, &mut window) {
                turn = Some(collected);
            }
            host.window = window;
        }
    }
    if turn.is_none() {
        // Undelivered tickets are invalidated; the turn goes with them.
        let _ = host.kernel_mut().abort_stream(round.stream, now);
        // `abort_stream` turned every still-Waiting call into Cancelled.
        // Report those terminals now, before `collect_stream` removes the
        // aborted stream and with it the kernel's per-call status table.
        report_undispatched_rejections(host, round, now);
        let mut window = std::mem::replace(&mut host.window, crate::timing::Window::new(1));
        let collected = host.kernel_mut().collect_stream(round.stream, &mut window);
        host.window = window;
        let _ = collected;
        drop_intents(host, round, now, "the kernel stream was aborted before the sealed commands ran");
    } else if let Some(mut turn) = turn.take() {
        let owner_revoked = host
            .kernel()
            .lookup(round.source)
            .is_some_and(|slot| slot.fully_revoked);
        if round.cancel_deferred || host.stop_requested() || owner_revoked {
            drop_intents(host, round, now, &reason);
        } else {
            let queued = std::mem::take(&mut round.deferred);
            for item in queued {
                intents::apply_turn(host, round, &mut turn, &item, now);
            }
            let waiting_effects = std::mem::take(&mut round.after_deferred);
            for item in waiting_effects {
                round.refuse(&item, "the round was aborted before this effect could run");
            }
        }
        if let Some(state) = host.round_mut(round.id) {
            state.turn = Some(turn);
        }
    }
    // Whatever is still held or waiting is reported, never dropped silently.
    let held = std::mem::take(&mut round.held);
    for item in held {
        round.refuse(&item, "the barrier was not released before the round ended");
    }
    emit_refusals(host, round, now);
    round.state = ModelState::Done;
    host.capture_model_round_failure(round);
    match round.payload_budget_refusal {
        Some(refusal) => host.fail_round_with_accepted_payload_refusal(round.id, &reason, refusal, now),
        None => host.fail_round(round.id, &reason, now),
    }
    true
}

/// Report every intent the round could not execute.
fn drop_intents(host: &Host, round: &mut ModelRound, now: u64, reason: &str) {
    for item in std::mem::take(&mut round.deferred) {
        round.refuse(&item, reason);
    }
    for item in std::mem::take(&mut round.after_deferred) {
        round.refuse(&item, reason);
    }
    emit_refusals(host, round, now);
}

/// Open a second kernel stream on the collected turn, for the effects that
/// waited for an intent which needed the turn.
fn reopen_stream(host: &mut Host, round: &mut ModelRound, now: u64) -> bool {
    let Some(turn) = round.turn.take() else {
        return false;
    };
    match host.kernel_mut().open_stream(turn, now) {
        Ok(stream) => {
            round.stream = stream;
            // Calls and per-stream id sets belong to the old stream. The
            // round-wide effect id counter does not reset: a new stream's
            // first effect gets the next id, never an id already used in this
            // round, so events are never mistaken for the old stream's.
            round.calls.clear();
            round.dispatched_effects.clear();
            round.settled_effects.clear();
            round.reopened = true;
            if let Some(state) = host.round_mut(round.id) {
                state.stream = Some(stream);
            }
            intents::resume_effects(host, round, now);
            release_barriers(host, round, now);
            true
        }
        Err(turn) => {
            round.turn = Some(turn);
            false
        }
    }
}

/// Replay the intents a barrier held once everything before it settled.
fn release_barriers(host: &mut Host, round: &mut ModelRound, now: u64) {
    if !round.barrier_clear(host.kernel()) {
        return;
    }
    round.barrier = None;
    let wait = round.wait_call_id.take();
    round.control_result(wait, "settled");
    let held = std::mem::take(&mut round.held);
    for queued in held {
        intents::resume_stream(host, round, queued, now);
    }
}

/// Record the stages this executor observes from the bridge and the ledger.
fn sync_timeline(bus: &crate::obs::EventBus, rounds: &super::RoundTable, round: &mut ModelRound) {
    let Some((cursor, events)) = bus.round_effects_since(round.id.get(), round.bus_cursor) else {
        return;
    };
    round.bus_cursor = cursor;
    // Another round can evict a dispatch or local output before the next
    // pump. Prefer the bridge's original timestamp over a later receipt.
    let mut first_action = round.timeline.first_action_us;
    if round.next_effect_id != 0
        && round.timeline.receipt_us.is_none()
        && let Some(state) = rounds.get(round.id)
    {
        first_action = first_action.or(state.timeline.first_action_us);
        round.timeline.commit_start_us = state.timeline.commit_start_us;
        round.timeline.commit_end_us = state.timeline.commit_end_us;
        round.timeline.receipt_us = state.timeline.receipt_us;
    }
    for event in events {
        // Remember which effects have a bridge dispatch and which already
        // carry a terminal event, so a rejection reported below is never a
        // second terminal for one of them.
        if let Some(effect_id) = event.data.get("effect_id").and_then(serde_json::Value::as_u64) {
            match event.kind.as_str() {
                "effect.dispatched" => {
                    round.dispatched_effects.insert(effect_id);
                }
                "effect.applied" | "effect.rejected" | "effect.uncertain" => {
                    round.settled_effects.insert(effect_id);
                }
                _ => {}
            }
        }
        if first_action.is_none()
            && matches!(
                event.kind,
                EventKind::EffectDispatched | EventKind::EffectApplied | EventKind::EffectUncertain
            )
        {
            first_action = Some(event.at_us);
        }
    }
    if round.timeline.first_action_us.is_none()
        && let Some(at) = first_action
    {
        round.timeline.first_action_us = Some(at);
        bus.emit(
            at,
            EventKind::RoundFirstAction,
            Some(round.source),
            Some(round.id.get()),
            json!({}),
        );
    }
}

fn profile_of(host: &Host, id: RoundId) -> (crate::inference::Effort, Protocol) {
    host.round(id)
        .and_then(|state| state.config.as_ref())
        .map(|config| {
            let profile = crate::triggers::plan::profile(&config.inference);
            (profile.effort, profile.protocol)
        })
        .unwrap_or((crate::inference::Effort::None, Protocol::Functions))
}

/// The window in which the capture blocks of this round became ready.
fn capture_window(host: &Host, id: RoundId, recipe: Option<&Recipe>) -> (Option<u64>, Option<u64>) {
    let (Some(state), Some(recipe)) = (host.round(id), recipe) else {
        return (None, None);
    };
    // Use the same feed keys as assembly. An active view replaces the
    // configured capture feeds for this turn only, even if they remain staged.
    let staged = host.staged_for_round(state.source, state.version.get());
    let prepared = assembly::RoundInputs::new(&state.prepared, staged, host.scene().generation);
    let mut times = recipe.blocks.iter().filter_map(|block| match block {
        Block::Feed(feed) => prepared.get(feed.id).map(|block| block.prepared_us),
        _ => None,
    });
    let Some(first) = times.next() else {
        return (None, None);
    };
    let (start, end) = times.fold((first, first), |(start, end), at| (start.min(at), end.max(at)));
    (Some(start), Some(end))
}

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Functions => "functions",
        Protocol::Compact => "compact",
        Protocol::Symbols => "symbols",
    }
}

/// The parser of a round with its symbol table and the symbols the host
/// cannot express.
type ParserSetup = (Parser, Vec<(char, IntentKind)>, Vec<char>);

/// The parser of a round, chosen by the output protocol. The Symbols table
/// comes from the offers the recipe binds. A symbol whose bound action the
/// host cannot express is still bound, to a placeholder the round refuses
/// with a receipt: the model was told the symbol exists, so an unmappable
/// symbol must not abort the whole round.
fn parser_for(
    protocol: Protocol,
    recipe: Option<&Recipe>,
) -> Result<ParserSetup, ParseError> {
    match protocol {
        Protocol::Functions | Protocol::Compact => {
            Ok((Parser::new(protocol), Vec::new(), Vec::new()))
        }
        Protocol::Symbols => {
            let mut bindings = Vec::new();
            let mut unmappable = Vec::new();
            if let Some(recipe) = recipe {
                for block in &recipe.blocks {
                    if let Block::Tools(offers) = block {
                        for offer in offers {
                            match offer {
                                Offer::Symbol { code, action, .. } => {
                                    match intents::effect_of_action(action) {
                                        Some(effect) => {
                                            bindings.push((*code, IntentKind::Effect(effect)))
                                        }
                                        None => {
                                            unmappable.push(*code);
                                            bindings.push((
                                                *code,
                                                IntentKind::Effect(super::intent::Effect::new(
                                                    super::intent::Op::Drag,
                                                    super::intent::Target::None,
                                                    None,
                                                    None,
                                                )),
                                            ));
                                        }
                                    }
                                }
                                Offer::SymbolMacro { code, id, version, .. } => {
                                    bindings.push((
                                        *code,
                                        IntentKind::Macro {
                                            id: format!("{id}@{version}"),
                                            args: Vec::new(),
                                        },
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            let parser = Parser::symbols(bindings.clone())?;
            Ok((parser, bindings, unmappable))
        }
    }
}

/// Use one canonical call id for the intent, its history and its result.
/// An item completion can replace an earlier synthesized call, while an
/// argument completion after the provider item must leave that item intact.
fn remember_output_item(
    output: &mut Vec<Value>,
    parser: &Parser,
    event: ParseEvent,
    newly_sealed: bool,
    free_text: bool,
) -> Option<String> {
    let mut item = match event {
        ParseEvent::ItemDone(mut value) => {
            let item = if value["item"].is_object() {
                value["item"].take()
            } else {
                value
            };
            match item["type"].as_str() {
                Some("function_call") => item,
                Some("message") if !free_text => return None,
                Some("message" | "tool_search_call") => {
                    output.push(item);
                    return None;
                }
                _ => return None,
            }
        }
        ParseEvent::FunctionArgsDone { call_id, .. } if newly_sealed => {
            json!({"type": "function_call", "call_id": call_id})
        }
        _ => return None,
    };

    let raw_id = item["call_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or_else(|| item["id"].as_str())?;
    let (call_id, name, arguments) = parser.sealed_function(raw_id)?;
    if item["call_id"] != call_id {
        item["call_id"] = json!(call_id);
    }
    if item["name"].as_str().is_none_or(str::is_empty) {
        item["name"] = json!(name);
    }
    if item["arguments"].as_str().is_none_or(str::is_empty) {
        item["arguments"] = json!(std::str::from_utf8(arguments).ok()?);
    }
    if let Some(existing) = output.iter_mut().find(|value| {
        value["type"] == "function_call" && value["call_id"].as_str() == Some(call_id)
    }) {
        *existing = item;
    } else {
        output.push(item);
    }
    Some(call_id.to_owned())
}

fn map_event(event: &TransportEvent) -> ParseEvent {
    match event {
        TransportEvent::TextDelta(text) => ParseEvent::TextDelta(text.clone()),
        TransportEvent::ItemAdded(value) => ParseEvent::ItemAdded(value.clone()),
        TransportEvent::ItemDone(value) => ParseEvent::ItemDone(value.clone()),
        TransportEvent::FunctionArgsDelta { call_id, delta } => ParseEvent::FunctionArgsDelta {
            call_id: call_id.clone(),
            delta: delta.clone(),
        },
        TransportEvent::FunctionArgsDone {
            call_id,
            name,
            arguments,
        } => ParseEvent::FunctionArgsDone {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        },
        TransportEvent::ReasoningDelta(text) => ParseEvent::ReasoningDelta(text.clone()),
        TransportEvent::Completed { usage } => ParseEvent::Completed { usage: usage.clone() },
        TransportEvent::Failed { error } => ParseEvent::Failed { error: error.clone() },
        TransportEvent::Cancelled => ParseEvent::Failed {
            error: "cancelled".to_owned(),
        },
        TransportEvent::Other { event, data } => ParseEvent::Other {
            event: event.clone(),
            data: data.clone(),
        },
    }
}

/// The error a kernel tools call reports, in words.
pub fn tools_error(error: &ToolsError) -> String {
    match error {
        ToolsError::Unknown => "unknown stream".to_owned(),
        ToolsError::Closed => "the stream is closed".to_owned(),
        ToolsError::Duplicate => "duplicate call".to_owned(),
        ToolsError::Dependency => "unknown dependency".to_owned(),
        ToolsError::Invalid => "the kernel refused the command".to_owned(),
        ToolsError::Limit => "the round limit is reached".to_owned(),
        ToolsError::Incomplete => "the stream is incomplete".to_owned(),
        ToolsError::Clock => "the clock ran backwards".to_owned(),
        ToolsError::Busy => "the stream is busy".to_owned(),
        ToolsError::TurnTaken => "the host holds this round's turn".to_owned(),
        ToolsError::Mismatch => "the turn given back is not the one that was taken".to_owned(),
    }
}

/// A short intent label for events.
pub fn intent_name(intent: &Intent) -> &'static str {
    match &intent.kind {
        IntentKind::Effect(effect) => effect.op.name(),
        IntentKind::View(_) => "view",
        IntentKind::Trace(_) => "trace",
        IntentKind::Manage { .. } => "tg",
        IntentKind::Macro { .. } => "macro",
        IntentKind::Define { .. } => "define",
        IntentKind::Publish { .. } => "define",
        IntentKind::Signal { .. } => "signal",
        IntentKind::Call { .. } => "call",
        IntentKind::Reply { .. } => "reply",
        IntentKind::Edit(_) => "edit",
        IntentKind::Sql { .. } => "sql",
        IntentKind::Program { .. } => "program",
        IntentKind::Text(_) => "text",
        IntentKind::Wait => "wait",
        IntentKind::End => "end",
        IntentKind::Renew => "renew",
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod errb_handoff_fault_tests {
    use super::*;
    use crate::contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind}};
    use crate::host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput}};
    use crate::obs::{EventKind, ObsEvent};
    use crate::security::{Mode, Policy, Rule};
    use crate::transport::{TransportEvent, testing::{ScriptedTransport, Step}};
    use crate::triggers::Event;
    use crate::{Handle, Rights, Ring, State};
    use std::{sync::Arc, thread, time::Duration};

    const NOW: u64 = 1_000_000;
    const NEW_SELF: &str = r#"new self {"source":{"kind":"periodic","period_ms":1000,"first_ms":null,"at_ms":null,"condition":null,"signal":null,"external":null},"limits":{"budget":{"rpm_class":"reserved"}},"input":{"blocks":[{"kind":"text","text":"new child"}]}}"#;

    fn open_policy() -> Policy {
        let mut policy = Policy::default();
        for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
            policy.set(rule, Mode::Off);
        }
        policy
    }

    fn model() -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec { channel: "errb".to_owned() });
        config.target.kind = TargetKind::Llm;
        config.inference.protocol = Protocol::Functions;
        config.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "stage children".to_owned(), ..Default::default() }];
        config.input.tools.core = true;
        config.limits.max_fires = Some(100);
        config.limits.expires_at_us = Some(9_000_000_000_000_000);
        config.lifecycle.renew_mode = RenewMode::Explicit;
        config
    }

    fn completed() -> Step { Step::Event(TransportEvent::Completed { usage: None }) }
    fn text(delta: &str) -> Step { Step::Event(TransportEvent::TextDelta(delta.to_owned())) }
    fn tg_sleep(call_id: &str, delay: u64) -> Step {
        Step::Event(TransportEvent::FunctionArgsDone { call_id: call_id.to_owned(), name: "tg".to_owned(), arguments: json!({"cmd": format!("sleep {delay}")}).to_string() })
    }
    fn tg_line(call_id: &str, cmd: &str) -> Step {
        Step::Event(TransportEvent::FunctionArgsDone { call_id: call_id.to_owned(), name: "tg".to_owned(), arguments: json!({"cmd": cmd}).to_string() })
    }

    struct Rig { host: Host, transport: ScriptedTransport, now: u64 }
    impl Rig {
        fn new(scripts: Vec<Vec<Step>>) -> Self {
            let mut config = HostConfig::default();
            config.security.policy = open_policy();
            let transport = ScriptedTransport::new(scripts);
            let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
            deps.model = Some(Arc::new(transport.clone()));
            deps.output = Arc::new(RecordingOutput::new());
            deps.clock = Arc::new(ManualClock::new(NOW));
            Self { host: Host::new(config, deps), transport, now: NOW }
        }
        fn parent(&mut self) -> Handle {
            self.host.register(0, Ring::System, Rights::ALL, Arc::new(model()), self.now).unwrap()
        }
        fn settle(&mut self, now: u64) {
            for _ in 0..4000 {
                self.host.step(now);
                if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() { return; }
                thread::sleep(Duration::from_micros(200));
            }
            panic!("host did not become idle at {now}");
        }
        fn events(&self, kind: &EventKind) -> Vec<ObsEvent> {
            self.host.bus().snapshot(0).into_iter().filter(|event| &event.kind == kind).collect()
        }
        fn deliver(&mut self) -> usize {
            self.host.deliver(Event::ExternalChannel { channel: "errb".to_owned() }, self.now)
        }
    }

    fn checkpoint_count(host: &Host) -> i64 {
        let location = host.archive().location().expect("wired archive");
        rusqlite::Connection::open(location).unwrap().query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn handoff_err_after_preflight_retires_new_and_sleep_children_without_touching_archive() {
        let mut rig = Rig::new(vec![vec![
            tg_line("c1", NEW_SELF),
            tg_sleep("c2", 800),
            text("FAILED_PARENT_OUTPUT"),
            completed(),
        ]]);
        let parent = rig.parent();
        let old_point = rig.host.kernel().slots[parent.slot].recipe.as_ref().expect("parent recipe").point.clone();
        let head_before = rig.host.archive().head(Some(parent));
        let pending_before = rig.host.archive().pending_points();
        let checkpoints_before = checkpoint_count(&rig.host);
        assert!(rig.host.archive().commit_ready().is_ok(), "the real preflight accepts before injection");
        crate::archive_host::fail_next_archive_handoff_once();
        assert_eq!(rig.deliver(), 1, "parent starts and enters its model round");
        rig.settle(NOW);
        assert_eq!(rig.transport.requests().len(), 1, "the round reached completion and handoff");
        let committed = rig.events(&EventKind::RoundCommitted);
        let aborted = rig.events(&EventKind::RoundAborted);
        assert_eq!(committed.len(), 0, "the handoff-refused round is never RoundCommitted: {committed:?}");
        assert_eq!(aborted.len(), 1, "the handoff refusal aborts the round explicitly: {aborted:?}");
        let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("archive commit failed") && reason.contains("injected archive handoff failure"), "refusal is the injected post-preflight handoff error: {reason}");
        assert_eq!(rig.host.archive().head(Some(parent)), head_before, "failed handoff changes no mapped head");
        assert_eq!(rig.host.archive().pending_points(), pending_before, "failed handoff enqueues no pending recovery point");
        assert_eq!(checkpoint_count(&rig.host), checkpoints_before, "failed handoff writes no checkpoint row");
        assert_eq!(rig.host.kernel().slots[parent.slot].active, 0, "the failed round releases its parent in-flight slot");
        let kernel = rig.host.kernel();
        let mut staged_children = 0usize;
        for (slot, child) in kernel.slots.iter().enumerate() {
            if slot == parent.slot || child.recipe.is_none() { continue; }
            staged_children += 1;
            assert!(child.generation > 0, "child slot {slot} was really installed as deferred new/sleep (generation={})", child.generation);
            assert!(child.state == State::Vacant, "child slot {slot} is retired after Err-B");
            assert!(child.awaiting.is_none(), "child slot {slot} no longer awaits the failed turn");
            assert!(!child.awaiting_commit_only, "sleep waiting flag cleared too");
            assert!(!child.rights.contains(Rights::FIRE), "retired child cannot fire");
            let point = &child.recipe.as_ref().unwrap().point;
            assert!(Arc::ptr_eq(point, &old_point), "child slot {slot} keeps its old seed prefix, not the unarchived branch point");
            assert!(point.parent().is_none(), "unarchived point would carry the old point as parent; retired child does not");
        }
        assert_eq!(staged_children, 2, "both deferred commands installed retired child slots");
        assert_eq!(rig.transport.requests().len(), 1, "retired staged children start no model round");
    }

    #[test]
    fn handoff_err_releases_new_parent_slot_and_a_later_delivery_commits() {
        let mut rig = Rig::new(vec![
            vec![tg_line("c1", NEW_SELF), text("FAILED_PARENT_OUTPUT"), completed()],
            vec![text("SECOND_DELIVERY_OUTPUT"), completed()],
        ]);
        let parent = rig.parent();
        let old_point = rig.host.kernel().slots[parent.slot].recipe.as_ref().expect("parent recipe").point.clone();
        let head_before = rig.host.archive().head(Some(parent));
        let pending_before = rig.host.archive().pending_points();
        let checkpoints_before = checkpoint_count(&rig.host);
        assert!(rig.host.archive().commit_ready().is_ok(), "the real preflight accepts before injection");
        crate::archive_host::fail_next_archive_handoff_once();
        assert_eq!(rig.deliver(), 1, "first delivery starts the round");
        rig.settle(NOW);
        assert_eq!(rig.transport.requests().len(), 1);
        assert_eq!(rig.events(&EventKind::RoundCommitted).len(), 0, "failed handoff never commits");
        assert_eq!(rig.events(&EventKind::RoundAborted).len(), 1);
        let reason = rig.events(&EventKind::RoundAborted)[0].data["reason"].as_str().unwrap_or_default().to_owned();
        assert!(reason.contains("injected archive handoff failure"), "{reason}");
        assert_eq!(rig.host.archive().head(Some(parent)), head_before);
        assert_eq!(rig.host.archive().pending_points(), pending_before);
        assert_eq!(checkpoint_count(&rig.host), checkpoints_before);
        assert_eq!(rig.host.kernel().slots[parent.slot].active, 0, "first parent slot released");
        let child = rig.host.kernel().slots.iter().enumerate().find(|(slot, child)| *slot != parent.slot && child.recipe.is_some()).expect("the new child was installed deferred").1;
        assert!(child.generation > 0, "the new child was installed deferred");
        assert!(child.state == State::Vacant && child.awaiting.is_none() && !child.rights.contains(Rights::FIRE), "deferred new child retired on Err-B");
        assert!(Arc::ptr_eq(&child.recipe.as_ref().unwrap().point, &old_point), "child never points to the unarchived branch");
        // The one-shot failure was consumed by the first handoff. The same parent
        // must be able to start a new round; only this delivery may commit.
        assert_eq!(rig.deliver(), 1, "the Err-B round released its in-flight slot for a later delivery");
        rig.settle(NOW);
        assert!(rig.transport.requests().len() >= 2, "the later delivery reaches the transport (started={})", rig.transport.requests().len());
        assert_eq!(rig.events(&EventKind::RoundCommitted).len(), 1, "the retry commit is observed even if a later maintenance/grace round starts");
        let all_aborts = rig.events(&EventKind::RoundAborted);
        assert_eq!(all_aborts.iter().filter(|event| event.data["reason"].as_str().unwrap_or_default().contains("injected archive handoff failure")).count(), 1, "the injected refusal aborts exactly one round");
        assert_eq!(rig.events(&EventKind::RoundCommitted).len(), 1, "only the accepted later delivery emits RoundCommitted");
        let mut head_after = None;
        for _ in 0..400 {
            rig.host.step(NOW);
            if let Some(head) = rig.host.archive().head(Some(parent)) { head_after = Some(head); break; }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(head_after.is_some(), "the successful later delivery publishes an archived head");
        assert_ne!(head_after, head_before, "only the accepted later point advances the head");
        assert!(checkpoint_count(&rig.host) > checkpoints_before, "only the accepted later delivery adds a checkpoint");
        assert!(rig.transport.requests().len() >= 2, "the successful retry happened with no child-owned round required");
    }

    #[test]
    fn end_aborted_refuses_deferred_intents_on_estop_cancel_and_revoke_but_keeps_transport_break() {
        for mode in ["estop", "cancel_round", "revoke", "transport_break"] {
            let mut rig = Rig::new(vec![vec![]]);
            let parent = rig.parent();
            assert_eq!(rig.deliver(), 1, "{mode}: first delivery starts round");
            let id = rig.host.llm_rounds.iter().next().expect("active round").id;
            let mut round = rig.host.llm_rounds.take(id).expect("take active round");
            round.deferred.push(Queued {
                intent: crate::host::intent::Intent {
                    seq: 1,
                    kind: IntentKind::Manage {
                        tg: NEW_SELF.to_owned(),
                    },
                },
                call_id: Some("c1".to_owned()),
            });
            rig.host.llm_rounds.push(round);

            match mode {
                "estop" => rig.host.estop("stop"),
                "cancel_round" => cancel_round(&mut rig.host, id, "explicit cancel", NOW),
                "revoke" => {
                    assert!(rig.host.kernel_mut().revoke(None, parent, Rights::ALL, |_, _, _| true));
                    pump(&mut rig.host, NOW);
                }
                "transport_break" => {
                    let mut round = rig.host.llm_rounds.take(id).expect("take round");
                    abort(&mut rig.host, &mut round, "transport failed: broken pipe", NOW);
                    assert!(end_aborted(&mut rig.host, &mut round, NOW));
                }
                _ => unreachable!(),
            }
            rig.settle(NOW);

            let children = rig
                .host
                .kernel()
                .slots
                .iter()
                .enumerate()
                .filter(|(slot, s)| *slot != parent.slot && s.recipe.is_some())
                .count();
            assert_eq!(rig.events(&EventKind::RoundCommitted).len(), 0, "{mode}: must not commit");
            assert_eq!(rig.events(&EventKind::RoundAborted).len(), 1, "{mode}: must emit RoundAborted");
            if mode == "transport_break" {
                assert_eq!(children, 1, "{mode}: transport break preserves sealed intent execution");
            } else {
                assert_eq!(children, 0, "{mode}: cancelled/estopped/revoked round must NOT run deferred intents");
            }
            assert_eq!(rig.host.kernel().slots[parent.slot].active, 0, "{mode}: parent slot released");
        }
    }
}
