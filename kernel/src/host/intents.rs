//! Model intents to kernel effects, management commands, signals and replies.
//!
//! Effects are enqueued the moment they are sealed, through the kernel entry
//! the round's protocol offers. Everything that needs the turn itself — the
//! management language, a reply, a signal, a call, a program and the two
//! selector effects — runs on the stream as well: the host takes the turn out
//! of the open stream (`Kernel::take_stream_turn`), runs the intent on it and
//! gives it back (`Kernel::restore_stream_turn`), so a revocation, a stop or a
//! grant takes effect at once and the effects sealed after it are checked
//! under the new permissions. A new instance of the round's own Trigger is the
//! one command that still waits for the committing phase: it is created from
//! the branch this round commits.
//!
//! The configuration snapshot is a hard boundary: an action, a macro, a
//! lifecycle verb or an action count outside `output.*` is refused with a short
//! receipt and nothing is executed.
//!
//! Owned by task T05. See `docs/ARCHITECTURE.md` section 6 and `docs/HOST-LLM.md`.
use super::{
    Host,
    intent::{Effect, Intent, IntentKind, Op, Target as IntentTarget, TrackMethod},
    llm::{self, Barrier, CallRecord, ModelRound, PendingCall, Sealed},
};
use crate::{
    Turn,
    input::Button,
    obs::EventKind,
    tools::Action,
};
use serde_json::{Value, json};

/// One sealed intent with the provider call it came from.
#[derive(Debug, Clone)]
pub struct Queued {
    pub intent: Intent,
    pub call_id: Option<String>,
}

/// Record a newly sealed intent in stream order, then try to execute it.
pub fn apply_stream(host: &mut Host, round: &mut ModelRound, queued: Queued, now: u64) {
    // A later delta may arrive before a wait releases this call. Account
    // for the tentative history now, just like the provider's function_call.
    // Do not dispatch, acknowledge or commit it ahead of the barrier.
    if let IntentKind::Text(text) = &queued.intent.kind
        && !selector_only(round)
        && accepts_text(round)
    {
        round.push_free_text(text);
    }
    resume_stream(host, round, queued, now);
}

/// Replaying a held tail (possibly through another wait) must not record
/// its text twice.
pub(super) fn resume_stream(host: &mut Host, round: &mut ModelRound, queued: Queued, now: u64) {
    if round.barrier.is_some() {
        round.held.push(queued);
        return;
    }
    dispatch(host, round, queued, now);
}

/// Handle one intent once the turn is back in the host's hands.
pub fn apply_turn(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    now: u64,
) {
    match &queued.intent.kind {
        IntentKind::Manage { tg } => manage(host, round, turn, queued, tg, now),
        IntentKind::Reply { value } => {
            if host.kernel_mut().reply(turn, value.clone()) {
                round.tool_result(queued, json!({"replied": true}));
            } else {
                round.refuse(queued, "this round was not invoked by a call");
            }
        }
        IntentKind::Signal { to, payload } => {
            signal(host, round, turn, queued, to, payload.clone(), now)
        }
        IntentKind::Call { to, args } => call(host, round, turn, queued, to, args.clone(), now),
        IntentKind::Edit(ops) => archive_edit(host, round, turn, queued, ops),
        IntentKind::Sql { query, args } => archive_sql(host, round, turn, queued, query, args),
        IntentKind::Trace(raw) => host.trace_intent(round, queued, raw),
        IntentKind::Program {
            program,
            function,
            args,
        } => run_program(
            host,
            round,
            turn,
            queued,
            (program.clone(), function.clone(), args.clone()),
            now,
        ),
        IntentKind::Macro { .. } | IntentKind::Define { .. } | IntentKind::Publish { .. } => {
            macro_intent(host, round, queued, now)
        }
        IntentKind::Effect(effect) if matches!(effect.op, Op::Any | Op::Track) => {
            tool_effect(host, round, turn, queued, effect, now)
        }
        _ => {}
    }
}

/// `edit` tool: apply Keep/Delete/Edit to the checkpoint this round actually
/// runs from and rebase the in-flight turn so its commit hangs under the new
/// edit node.
#[cfg(feature = "sqlite")]
fn archive_edit(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    ops: &[super::intent::EditOp],
) {
    use crate::archive_host::{ArchiveHost, EditOp as ArchiveEditOp, RoundRef};
    let node = turn
        .recipe
        .as_ref()
        .and_then(|recipe| host.archive().node_of(&recipe.point));
    let round_ref = match node {
        Some(node) => RoundRef::trigger(round.source, turn.ring(), node),
        None => RoundRef::mapped(round.source, turn.ring()),
    };
    let ops: Vec<ArchiveEditOp> = ops.iter().map(ArchiveEditOp::from).collect();
    // Apply the commit barrier before publishing: rebasing the turn onto
    // its own edit would otherwise hide a concurrent head change at commit.
    let trigger = Some(round.source);
    let follow = round.config.as_ref().is_none_or(|config| config.context.follow);
    let require_current = host.archive().edit_epoch(trigger) != round.archive_edit_epoch
        || (follow && host.archive().head_version(trigger) != round.archive_head_version);
    match host.archive_mut().edit_with_head_check(&round_ref, &ops, require_current) {
        Ok(outcome) => {
            if let Err(error) = ArchiveHost::rebase_turn(turn, &outcome) {
                round.refuse(queued, &error.to_string());
                return;
            }
            let moved = host.kernel_mut().retarget_prompt_from(
                round.source,
                outcome.prefix.clone(),
                Some(outcome.node),
            );
            // An accepted branch edit is a real control action.
            round.pure_view = false;
            round.tool_result(
                queued,
                json!({
                    "node": outcome.node,
                    "branch": outcome.branch,
                    "prefix_items": outcome.prefix_items,
                    "rebranched": outcome.rebranched(),
                    "moved": moved,
                }),
            );
        }
        Err(error) => {
            let message = error.to_string();
            if message.starts_with("rejected: stale edit:") {
                round.archive_conflict = Some(message.clone());
            }
            round.refuse(queued, &message);
        }
    }
}

#[cfg(not(feature = "sqlite"))]
fn archive_edit(
    _host: &mut Host,
    round: &mut ModelRound,
    _turn: &mut Turn,
    queued: &Queued,
    _ops: &[super::intent::EditOp],
) {
    round.refuse(queued, "no context archive is wired into this host");
}

/// `sql` tool: run one read-only query as the round's principal over the
/// shared archive. Rows/Empty are a tool result; refusals and failures are
/// reported with their distinct reasons and never leak unauthorized rows.
#[cfg(feature = "sqlite")]
fn archive_sql(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &Turn,
    queued: &Queued,
    query: &str,
    args: &[Value],
) {
    use crate::archive_host::RoundRef;
    if host.archive().is_wired() && !host.archive().writes_ready() {
        // A pending commit must not be answered from the previous SQL view.
        round.tool_result(
            queued,
            json!({"state": "NotYetVisible", "text": "[sql] failed: not yet visible"}),
        );
        return;
    }
    let round_ref = RoundRef::trigger(round.source, turn.ring(), 0);
    match host.archive().sql_query(&round_ref, query, args) {
        Ok(text) => round.tool_result(
            queued,
            json!({"state": format!("{:?}", text.state()), "text": text.text()}),
        ),
        Err(error) => {
            let (state, text) = match &error {
                crate::archive_host::Error::NotAuthorized => (
                    "NotAuthorized",
                    "[sql] failed: not authorized".to_owned(),
                ),
                crate::archive_host::Error::NotWired(reason) => (
                    "NotWired",
                    format!("[sql] not-wired: {reason}"),
                ),
                crate::archive_host::Error::NoArchive => (
                    "NotWired",
                    "[sql] not-wired: this host has no context archive".to_owned(),
                ),
                crate::archive_host::Error::QueryFailed(_) => (
                    "Failed",
                    format!("[sql] failed: {error}"),
                ),
                _ => ("Rejected", format!("[sql] failed: {error}")),
            };
            round.tool_result(queued, json!({"state": state, "text": text}));
        }
    }
}

#[cfg(not(feature = "sqlite"))]
fn archive_sql(
    _host: &mut Host,
    round: &mut ModelRound,
    _turn: &Turn,
    queued: &Queued,
    _query: &str,
    _args: &[Value],
) {
    round.refuse(queued, "no context archive is wired into this host");
}

fn accepts_text(round: &ModelRound) -> bool {
    round.config.as_ref().is_none_or(|c| c.output.free_text)
}

fn selector_only(round: &ModelRound) -> bool {
    round
        .caller_twin
        .recipe
        .as_ref()
        .is_some_and(|recipe| recipe.macro_only && recipe.protocol() == crate::inference::Protocol::Functions)
}

fn dispatch(host: &mut Host, round: &mut ModelRound, queued: Queued, now: u64) {
    // A formal `macro_selector` round has exactly one offered tool: `run`.
    // Its immutable recipe flag (not the editable model config) is
    // authoritative, matching macro_host::invoke's selector snapshot guard.
    // Everything else is refused here before any host-level route such as
    // archive edit/sql, management, signal, trace or a direct effect can
    // inspect grants or touch state. These forged intents still receive an
    // explicit receipt and intent.refused, never a silent lifecycle commit.
    // `Completed` also seals the harmless protocol end marker without a tool
    // call id. That lifecycle marker stays acceptable; a forged `end` tool call
    // has a call id and is refused like every other non-run tool.
    let protocol_end = queued.call_id.is_none() && matches!(&queued.intent.kind, IntentKind::End);
    if selector_only(round)
        && !protocol_end
        && !(matches!(&queued.intent.kind, IntentKind::Macro { .. })
            && queued.call_id.as_deref().is_some_and(|id| round.parser.is_selector_run(id)))
    {
        let tool = llm::intent_name(&queued.intent);
        round.sealed.insert(queued.intent.seq, Sealed::Other);
        round.refuse(&queued, &format!("tool `{tool}` is not offered in this macro selector round; only `run` may choose an advertised macro"));
        return;
    }
    match &queued.intent.kind {
        IntentKind::View(raw) => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            host.view_intent(round, &queued, raw, now);
        }
        IntentKind::Trace(_) => {
            round.sealed.insert(queued.intent.seq, Sealed::Turn);
            with_turn(host, round, &queued, now);
        }
        IntentKind::Effect(effect) => {
            round.sealed.insert(queued.intent.seq, Sealed::Effect);
            effect_intent(host, round, &queued, effect, now)
        }
        IntentKind::Text(_) => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            if accepts_text(round) {
                round.control_result(queued.call_id, "accepted");
            } else {
                round.refuse(&queued, "free text is not allowed in this round");
            }
        }
        IntentKind::Wait => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            round.barrier = Some(Barrier {
                before: round.calls.len(),
            });
            round.wait_call_id = queued.call_id;
        }
        IntentKind::End => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            round.ended = true;
            round.control_result(queued.call_id, "ended");
        }
        IntentKind::Renew => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            if lifecycle_allows(round, "renew") {
                round.renew = true;
                round.control_result(queued.call_id, "requested");
            } else {
                round.refuse(&queued, "renew is not allowed in this round");
            }
        }
        IntentKind::Macro { .. } | IntentKind::Define { .. } | IntentKind::Publish { .. } => {
            round.sealed.insert(queued.intent.seq, Sealed::Other);
            macro_intent(host, round, &queued, now)
        }
        // A new instance of this round's own Trigger is created from the
        // branch the round commits: it waits for the committing phase.
        IntentKind::Manage { tg } if creates_self(tg, round) => {
            round.sealed.insert(queued.intent.seq, Sealed::Deferred);
            round.deferred.push(queued);
        }
        // An edit needs the committing phase: a pending previous commit may
        // not be stamped yet, and the CAS head check must happen after the
        // stream's effects settled.
        IntentKind::Edit(_) => {
            round.sealed.insert(queued.intent.seq, Sealed::Deferred);
            round.deferred.push(queued);
        }
        // Everything else that needs the turn runs on the stream: the host
        // takes the turn out of the open stream and gives it back.
        _ => {
            round.sealed.insert(queued.intent.seq, Sealed::Turn);
            with_turn(host, round, &queued, now);
        }
    }
}

/// Run one intent on the round's turn while the stream is open: take the turn
/// out of the kernel, run the intent, give it back. The kernel refuses new
/// submissions and every closing step while the turn is out, and nothing else
/// runs in between: the host is the single writer.
fn with_turn(host: &mut Host, round: &mut ModelRound, queued: &Queued, now: u64) {
    let mut turn = match host.kernel_mut().take_stream_turn(round.stream) {
        Ok(turn) => turn,
        Err(error) => {
            round.refuse(
                queued,
                &format!(
                    "the round's turn is not available: {}",
                    llm::tools_error(&error)
                ),
            );
            return;
        }
    };
    apply_turn(host, round, &mut turn, queued, now);
    give_back(host, round, turn, now);
}

/// Give the turn of an open stream back to the kernel. The kernel answers
/// `Mismatch` when the turn is not the one that was taken and hands it back
/// unchanged: the round can then no longer close through its stream, so it
/// ends here, with the reason. The stream is closed out explicitly
/// (`Kernel::abandon_stream`), so the instance releases the permit and the
/// admission slot of a round that will never finish; the turn the host still
/// holds goes back through the round table. Nothing is dropped silently and no
/// Trigger is pinned by a failed hand-back.
pub(super) fn give_back(host: &mut Host, round: &mut ModelRound, turn: Turn, now: u64) {
    if let Err((turn, error)) = host.kernel_mut().restore_stream_turn(round.stream, turn) {
        let reason = format!(
            "the kernel refused this round's turn: {}",
            llm::tools_error(&error)
        );
        round.aborted = Some(reason.clone());
        round.cancel.cancel();
        // A failed hand-back ends the round without the usual abort/terminal
        // pass: return this stream's accepted-payload reservation here, before
        // the round is removed. `take_budget_reserved` makes any later release
        // of the same stream a no-op, so this cannot subtract twice.
        llm::release_normal_payload_budget(host, round);
        // The stream stays taken in the kernel and no later call can close
        // it: end it here, so the instance does not keep what the round held.
        let abandoned = host.kernel_mut().abandon_stream(round.stream);
        host.bridge_mut().cancel_pending_for(round.stream);
        host.bridge_mut().release_for(Some(round.id), now);
        host.bus.emit(
            now,
            EventKind::Other("round.cancelling".to_owned()),
            Some(round.source),
            Some(round.id.get()),
            json!({"reason": reason, "stream_abandoned": abandoned}),
        );
        for item in std::mem::take(&mut round.deferred) {
            round.refuse(&item, &reason);
        }
        for item in std::mem::take(&mut round.after_deferred) {
            round.refuse(&item, &reason);
        }
        for item in std::mem::take(&mut round.held) {
            round.refuse(&item, &reason);
        }
        llm::emit_refusals(host, round, now);
        if let Some(state) = host.round_mut(round.id) {
            state.turn = Some(turn);
        }
        round.state = llm::ModelState::Done;
        host.fail_round(round.id, &reason, now);
    }
}

/// Whether a management line creates a new instance of the round's own
/// Trigger: `new self`, or the id of the Trigger this round belongs to.
fn creates_self(line: &str, round: &ModelRound) -> bool {
    let mut words = line.split_whitespace();
    if words.next() != Some("new") {
        return false;
    }
    match words.next() {
        Some("self") => true,
        Some(name) => name == format!("T{}", round.source.slot() + 1),
        None => false,
    }
}


/// Direct actions in one stream use kernel dependency ids. A selector runs
/// on a child Trigger, so it must wait here for those same predecessors.
fn dependencies_ready(
    kernel: &crate::Kernel,
    round: &ModelRound,
    effect: &Effect,
) -> Result<bool, String> {
    use crate::tools::Status;
    let selector = matches!(effect.op, Op::Any | Op::Track);
    let mut ready = true;
    for seq in &effect.after {
        if round.refused.contains(seq) {
            return Err(format!("dependency {seq} was refused"));
        }
        match round.outcomes.get(seq) {
            Some(true) => continue,
            Some(false) => return Err(format!("dependency {seq} did not succeed")),
            None => {}
        }
        match round.sealed.get(seq) {
            None => return Err(format!("dependency {seq} is not a sealed intent")),
            Some(Sealed::Deferred) => ready = false,
            Some(Sealed::Turn) if round.pending_calls.iter().any(|call| call.seq == *seq) => {
                ready = false;
            }
            Some(Sealed::Effect) if selector => {
                let status = round.calls.iter().find(|call| call.seq == *seq)
                    .and_then(|call| kernel.status(round.stream, call.id));
                match status {
                    Some(Status::Success) => {}
                    Some(Status::Waiting | Status::Running) => ready = false,
                    _ => return Err(format!("dependency {seq} did not succeed")),
                }
            }
            _ => {}
        }
    }
    Ok(ready)
}

/// A refusal is actionable too. Do not repeatedly drain a queue that can
/// only advance when a receipt arrives or the stream is collected.
pub(super) fn can_resume_effects(kernel: &crate::Kernel, round: &ModelRound) -> bool {
    round.aborted.is_none()
        && round.after_deferred.iter().any(|queued| {
            matches!(&queued.intent.kind, IntentKind::Effect(effect)
                if !matches!(dependencies_ready(kernel, round, effect), Ok(false)))
        })
}

pub(super) fn resume_effects(host: &mut Host, round: &mut ModelRound, now: u64) {
    if can_resume_effects(host.kernel(), round) {
        // These intents entered the dependency queue before any active
        // barrier. Preserve their sealing order ahead of the held tail.
        for queued in std::mem::take(&mut round.after_deferred) {
            dispatch(host, round, queued, now);
        }
    }
}

/// One device effect: boundary checks, translation, kernel enqueue.
fn effect_intent(
    host: &mut Host,
    round: &mut ModelRound,
    queued: &Queued,
    effect: &Effect,
    now: u64,
) {
    // Plain raw device effects from model protocols (Functions tool chunks and
    // Compact/Symbol deltas) are outbound actions. The refreshed caller twin
    // carries the model's own image evidence and any inherited minima.
    // If it records an evidence generation Some(g) that differs from the
    // current scene.generation, refuse before action allow-checks, dependency
    // parking or kernel enqueue: the effect cannot enter a successor scene.
    // Evidence whose evidence_generation() is None does not trigger this top
    // gate, even after the scene moves; the ordinary checks below still apply.
    // A plainly time-expired raw effect that passes the ordinary preceding
    // checks and is admitted at the kernel enqueue path below stays on the
    // normal kernel path: it is queued and, when reserve/final dispatch sees
    // now >= its deadline, settles as Stale with the round's rejection event
    // and stale-action accounting. Other earlier refusals, dependency parking,
    // cancellation or existing settlement paths can still decide it first.
    // Selector effects instead leave through with_turn, tool_effect and
    // start_call, whose live-evidence gate still refuses them before a call is
    // created when time or generation has expired. Model macro/define/publish
    // intents do not use start_call: macro_host::handle_intent has its own
    // live-evidence gate that refuses them before publication or invocation.
    // Output-only delivery and explicit KeyUp cleanup keep their own existing
    // checks, as in the kernel expiry rule; validity alone on an evidence-free
    // model round keeps its prior path.
    let cleanup = matches!(effect.op, Op::Speak | Op::Display | Op::Announce | Op::Capture | Op::KeyUp);
    let generation_moved = round
        .caller_twin
        .evidence_generation()
        .is_some_and(|generation| generation != host.scene().generation);
    if !cleanup
        && round.caller_twin.has_frame_evidence()
        && generation_moved
    {
        round.refuse(queued, "stale_frame_evidence");
        return;
    }
    if let Some(reason) = round.config.as_deref().and_then(|config| {
        if !allowed_action(&config.output.actions, effect) {
            Some("the action is not allowed in this round")
        } else if round.actions >= config.output.max_actions {
            Some("the round reached its action limit")
        } else {
            None
        }
    }) {
        round.refuse(queued, reason);
        return;
    }
    // A symbol the recipe offers but the host cannot express is refused here,
    // with a receipt; it never aborts the round.
    if round.protocol == crate::inference::Protocol::Symbols
        && let Ok(code) = symbol_code(round, effect)
        && round.unmappable.contains(&code)
    {
        round.refuse(
            queued,
            &format!("the symbol {code} is bound to an action this host cannot express"),
        );
        return;
    }
    // A parked action has no kernel call id yet. Mark it too, so its own
    // successors cannot mistake the missing id for a satisfied dependency.
    // An action replayed on a new stream can itself start a pending call.
    match dependencies_ready(host.kernel(), round, effect) {
        Ok(true) => {}
        Ok(false) => {
            round.sealed.insert(queued.intent.seq, Sealed::Deferred);
            round.after_deferred.push(queued.clone());
            return;
        }
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    }
    // The two selector effects need a program turn: they are delivered to the
    // tool Trigger at once, through the round's own turn.
    if matches!(effect.op, Op::Any | Op::Track) {
        round.sealed.insert(queued.intent.seq, Sealed::Turn);
        with_turn(host, round, queued, now);
        return;
    }
    let wire = match action_wire(effect) {
        Ok(wire) => wire,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    let after: Vec<u32> = effect
        .after
        .iter()
        .filter_map(|seq| {
            round
                .calls
                .iter()
                .find(|call| call.seq == *seq)
                .map(|call| call.id)
        })
        .collect();
    // Stable round-wide effect id: the same id names this effect in
    // effect.queued, in the bridge's dispatched/terminal events and in the
    // kernel check that may deny it before dispatch. It survives a reopened
    // stream; the kernel call id is the explicit Functions id or the next
    // per-stream call number for the compact and symbol protocols.
    let effect_id = round.next_effect_id + 1;
    let call_id = match round.protocol {
        crate::inference::Protocol::Functions => effect_id as u32,
        crate::inference::Protocol::Compact | crate::inference::Protocol::Symbols => {
            round.calls.len() as u32 + 1
        }
    };
    let outcome = match round.protocol {
        crate::inference::Protocol::Functions => {
            let mut command = json!({"after": after, "action": wire});
            if !effect.extra_resources.is_empty() {
                command["extra_resources"] = json!(effect
                    .extra_resources
                    .iter()
                    .map(|r| r.name())
                    .collect::<Vec<_>>());
            }
            host.kernel_mut().tool_chunk(
                round.stream,
                call_id,
                command.to_string().as_bytes(),
                true,
                now,
            )
            .map(|()| 1usize)
        }
        crate::inference::Protocol::Compact => match compact_text(effect) {
            Ok(text) => host
                .kernel_mut()
                .compact_delta(round.stream, &text, now, |_| None),
            Err(reason) => {
                round.refuse(queued, &reason);
                return;
            }
        },
        crate::inference::Protocol::Symbols => match symbol_code(round, effect) {
            Ok(code) => {
                round.kernel_seq += 1;
                let seq = round.kernel_seq;
                host.kernel_mut().symbol_delta(
                    round.stream,
                    seq,
                    &code.to_string(),
                    now,
                )
            }
            Err(reason) => {
                round.refuse(queued, &reason);
                return;
            }
        },
    };
    match outcome {
        Ok(added) if added > 0 => {
            round.next_effect_id = effect_id;
            round.calls.push(CallRecord {
                id: call_id,
                effect_id,
                seq: queued.intent.seq,
                op: effect.op.name(),
            });
            if let Some(state) = host.round_mut(round.id) {
                state.bind_effect_id(round.stream, call_id, effect_id);
                if let Some(id) = &queued.call_id {
                    state.function_effects.insert(effect_id, super::round::FunctionEffect {
                        call_id: id.clone(),
                        device: None,
                    });
                }
            }
            round.actions += 1;
            // An effect accepted by the kernel is a real action; a refused
            // action or an invalid/rejected call never reaches this point.
            round.pure_view = false;
            // The model call that sealed this effect, when there was one, is
            // the join from a transport `call_id` to the round-local effect id.
            let mut data = json!({
                "effect_id": effect_id,
                "op": effect.op.name(),
                "seq": queued.intent.seq,
                "resources": effect.resources.iter().map(|r| r.name()).collect::<Vec<_>>(),
            });
            if !effect.extra_resources.is_empty() {
                data["extra_resources"] = json!(effect
                    .extra_resources
                    .iter()
                    .map(|r| r.name())
                    .collect::<Vec<_>>());
            }
            if let Some(call_id) = &queued.call_id {
                data["call_id"] = json!(call_id);
            }
            host.bus.emit(
                now,
                EventKind::EffectQueued,
                Some(round.source),
                Some(round.id.get()),
                data,
            );
        }
        Ok(_) => round.refuse(queued, "the kernel queued nothing for this effect"),
        Err(error) => {
            let reason = llm::tools_error(&error);
            round.refuse(queued, &reason);
        }
    }
}

/// `Any` and `Track`: the model round hands the selector to the tool Trigger
/// the host bound. The kernel binds both entry points to program turns, so the
/// effect runs in a program round and answers this call.
fn tool_effect(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    effect: &Effect,
    now: u64,
) {
    let name = match effect.op {
        Op::Any => "any",
        Op::Track => "track",
        _ => return,
    };
    let Some(handle) = host.tool_handle(name) else {
        round.refuse(
            queued,
            &format!("no {name} tool Trigger is bound to this host"),
        );
        return;
    };
    let mut payload = match effect.op {
        Op::Any => json!({
            "task": task_key(round),
            "count": effect.count.unwrap_or(1),
            "selector": selector_of(effect),
        }),
        _ => {
            let mut payload = json!({"track": track_reference(effect)});
            match &effect.target {
                IntentTarget::Track { method, .. } => {
                    // Legacy closed numeric method form: always pin the
                    // builtin version 1. Publishing a trusted_rust algorithm
                    // with the same name at a higher version must never make
                    // old {id, method} model text silently change behaviour.
                    payload["algorithm"] = json!(method.name());
                    payload["version"] = json!(1);
                }
                IntentTarget::TrackAlgorithm { algorithm, .. }
                | IntentTarget::TrackNameAlgorithm { algorithm, .. } => {
                    payload["algorithm"] = json!(algorithm.name);
                    if let Some(version) = algorithm.version {
                        payload["version"] = json!(version);
                    }
                }
                _ => {}
            }
            payload
        }
    };
    // Selector effects become a click inside the bound tool program. Carry
    // the declared extra classes with the payload so that final local click
    // can hold them; plain selector effects keep the historical payload.
    if !effect.extra_resources.is_empty() {
        payload["extra_resources"] = json!(effect
            .extra_resources
            .iter()
            .map(|r| r.name())
            .collect::<Vec<_>>());
    }
    // The host bound this Trigger as a tool: the binding is the authorization.
    start_call(
        host,
        round,
        turn,
        CallRequest {
            queued,
            handle,
            args: payload,
            tool_binding: true,
        },
        now,
    );
}

/// The host-issued identity for an any-click that did not explicitly join a
/// shared task. It includes the kernel, the caller handle generation and the
/// round, not just a reusable slot number and a round ordinal. It is namespaced
/// under `llm-auto:` so it can never collide with an explicit task string a
/// host caller supplies through the tool entry.
fn task_key(round: &ModelRound) -> String {
    format!("llm-auto:{:?}:{}", round.source, round.id.get())
}

fn selector_of(effect: &Effect) -> Value {
    match &effect.target {
        IntentTarget::Set { ids } => json!({"ids": ids}),
        IntentTarget::Object { id } => json!({"ids": [id]}),
        other => json!({"target": other}),
    }
}

fn track_reference(effect: &Effect) -> String {
    let method = match effect.target {
        IntentTarget::Track { method, .. } => method,
        _ => TrackMethod::LastPosition,
    };
    match &effect.target {
        IntentTarget::Track { id, .. } | IntentTarget::Object { id } => {
            format!("object:{id}:{}", method.name())
        }
        // A configured host-bound name is passed through verbatim: it is the
        // exact key `tools.vision.tracks[].name` / `bind_track` uses.
        IntentTarget::TrackName { name } | IntentTarget::TrackNameAlgorithm { name, .. } => name.clone(),
        // A numeric reference selects the binding configured under
        // object:<id>:<algorithm-name>; the selected (name,version) travels
        // separately in the tool payload.
        IntentTarget::TrackAlgorithm { id, algorithm } => format!("object:{id}:{}", algorithm.name),
        other => format!("{other:?}"),
    }
}

/// One management command. The receipt is the tool result of the call.
fn manage(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    line: &str,
    now: u64,
) {
    // A `tg` definition that only survives in history does not make the tool
    // current: the round's own configuration has to offer it.
    if !turn.recipe.as_ref().is_some_and(|r| r.offers_tg()) {
        round.refuse(queued, "the tg tool is not offered in this round");
        return;
    }
    if !lifecycle_allows_line(round, line) {
        round.refuse(queued, "this management command is not allowed in this round");
        return;
    }
    match host.harness_mut().tg(turn, line, now) {
        Ok(value) => {
            // A successful management command is a real control action, except
            // renewal-only (`+`, `Tn+`, `renew`) and read-only queries
            // (`list`, `get`, `perms`): those must not reset the pure-view fuse.
            let first = line.trim().split_whitespace().next().unwrap_or("");
            let renewal_or_query = line.trim().ends_with('+')
                || matches!(first, "renew" | "list" | "get" | "perms");
            if !renewal_or_query {
                round.pure_view = false;
            }
            round.tool_result(queued, value);
        }
        Err(error) => round.refuse(
            queued,
            &format!("the management command was refused: {error:?}"),
        ),
    }
}

/// One signal: a route the recipe binds, a live Trigger id, or a signal name.
fn signal(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    to: &str,
    payload: Value,
    now: u64,
) {
    // A model turn can carry frame evidence: either its own assembled image
    // bounds or minima inherited from a frame-reading Program/Macro parent.
    // Signals are outbound relays, so an expired deadline or a generation move
    // refuses them before route lookup or named fan-out. Validity alone on a
    // turn with no frame evidence is not taint and keeps the prior path.
    if turn.has_frame_evidence() && !host.turn_frame_evidence_live(turn, now) {
        round.refuse(queued, "stale_frame_evidence");
        return;
    }
    let model = host.model.is_some();
    let source = turn.source();
    let handle = route_of(turn, to).or_else(|| host.harness().resolve(to).ok());
    if let Some(handle) = handle {
        let allowed = host.harness().has(source, handle, "signal");
        // The payload travels with the signal: the round it starts reads it
        // with `Turn::signal_payload`, and a `Signal` input block puts it into
        // the prompt. Dropping it here would make the host bypass the kernel.
        let report = match host.kernel_for_admission().signal_with_report(
            turn,
            handle,
            payload,
            now,
            |_, _| allowed,
            || model,
        ) {
            Ok(report) => report,
            Err(error) => {
                round.refuse(
                    queued,
                    &format!("the signal was refused: {}", llm::tools_error(&error)),
                );
                return;
            }
        };
        let receipt = report.receipt(to);
        if report.admitted() > 0 {
            for child in report.turns {
                host.adopt_turn(child, now);
            }
            round.pure_view = false;
            // Existing success field (`signalled`) stays compatible; counts and
            // per-attempt reasons make partial/refused outcomes explicit.
            round.tool_result(queued, receipt);
        } else {
            let reason = signal_failure_message(to, &report);
            let mut receipt = receipt;
            receipt["error"] = json!(reason);
            round.refuse_receipt(queued, &reason, receipt);
        }
        return;
    }
    // A named signal reaches every instance subscribed to it; the kernel's
    // SIGNAL right is the gate, the host does not narrow it further.
    let report = match host.kernel_for_admission().signal_named_with_report(
        turn,
        to,
        payload,
        now,
        |_, _| true,
        || model,
    ) {
        Ok(report) => report,
        Err(error) => {
            round.refuse(
                queued,
                &format!("the signal was refused: {}", llm::tools_error(&error)),
            );
            return;
        }
    };
    if report.no_subscribers() {
        round.refuse(queued, "no instance subscribes to this signal");
        return;
    }
    let receipt = report.receipt(to);
    if report.admitted() == 0 {
        // There were subscribers: never call an all-refused send "no subscriber".
        let reason = signal_failure_message(to, &report);
        let mut receipt = receipt;
        receipt["error"] = json!(reason);
        round.refuse_receipt(queued, &reason, receipt);
        return;
    }
    for child in report.turns {
        host.adopt_turn(child, now);
    }
    round.pure_view = false;
    // All-admitted and partial both keep delivered:true for compatibility;
    // admitted/refused/pending/unknown/partial and attempt reasons are explicit.
    round.tool_result(queued, receipt);
}

/// Human/error string carrying the same structured counts as the tool receipt.
/// Used for refused signal intents and macro StepError diagnostics.
fn signal_failure_message(to: &str, report: &crate::triggers::SignalReport) -> String {
    let reasons = report
        .attempts
        .iter()
        .map(|attempt| {
            let outcome = if attempt.admitted {
                "admitted"
            } else if attempt.pending {
                "pending"
            } else if attempt.unknown {
                "unknown"
            } else {
                "refused"
            };
            match &attempt.reason {
                Some(reason) => format!("slot {}: {} ({})", attempt.handle.slot(), outcome, reason),
                None => format!("slot {}: {}", attempt.handle.slot(), outcome),
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "signal to `{to}` was not delivered: admitted={} refused={} pending={} unknown={} [{}]",
        report.admitted(),
        report.refused(),
        report.pending(),
        report.unknown(),
        reasons
    )
}

/// One call: the child round runs and its reply is this call's tool result.
fn call(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    to: &str,
    args: Value,
    now: u64,
) {
    let Some(handle) = route_of(turn, to).or_else(|| host.harness().resolve(to).ok()) else {
        round.refuse(queued, &format!("no route or Trigger is named {to}"));
        return;
    };
    start_call(
        host,
        round,
        turn,
        CallRequest {
            queued,
            handle,
            args,
            tool_binding: false,
        },
        now,
    );
}

/// One call the round issues to another Trigger.
struct CallRequest<'a> {
    queued: &'a Queued,
    handle: crate::Handle,
    args: Value,
    /// The host bound this Trigger as a tool: the binding is the authorization.
    tool_binding: bool,
}

fn start_call(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    request: CallRequest<'_>,
    now: u64,
) {
    let CallRequest {
        queued,
        handle,
        args,
        tool_binding,
    } = request;
    // Model calls are outbound too. Once frame evidence is stale by deadline
    // or observed generation movement, refuse before permission resolution,
    // kernel child delivery or pending-call bookkeeping. Validity alone on a
    // turn with no frame evidence is not taint and keeps the prior path.
    if turn.has_frame_evidence() && !host.turn_frame_evidence_live(turn, now) {
        round.refuse(queued, "stale_frame_evidence");
        return;
    }
    let model = host.model.is_some();
    let source = turn.source();
    // A tool the host bound is authorized by the binding, but the caller still
    // has to hold the kernel's `signal` right: a revocation takes it away, and
    // nothing below may hand it back. A call to any other Trigger needs the
    // host's own permission as well.
    let allowed = host.kernel().permits(source, crate::Rights::SIGNAL)
        && (tool_binding || host.harness().has(source, handle, "signal"));
    if !allowed {
        round.refuse(queued, "the call was not authorized for this Trigger");
        return;
    }
    let outcome = host.kernel_for_admission().call_via_host(turn, handle, args, now, model);
    match outcome {
        Some((child, reply)) => {
            // Any and Track each request one device action. Spend the
            // caller's output budget on admission, even when the child
            // subsequently finds no target. Ordinary calls are separate.
            if tool_binding {
                round.actions += 1;
            }
            host.adopt_turn(child, now);
            // A call / selector / program invocation that the kernel accepted
            // is a real control action. A refused call stays pure.
            round.pure_view = false;
            let timeout_ms = host.config().programs.call_timeout_ms;
            round.pending_calls.push(PendingCall {
                seq: queued.intent.seq,
                queued: queued.clone(),
                reply,
                deadline: (timeout_ms > 0)
                    .then(|| now.saturating_add(timeout_ms.saturating_mul(1_000))),
            });
        }
        None => round.refuse(queued, "the call was not authorized or could not be delivered"),
    }
}

/// One program request: the instance bound to that revision receives it.
fn run_program(
    host: &mut Host,
    round: &mut ModelRound,
    turn: &mut Turn,
    queued: &Queued,
    request: (String, Option<String>, Vec<Value>),
    now: u64,
) {
    let (name, function, args) = request;
    let (id, handle) = match host.program_endpoint(&name, function.as_deref()) {
        Ok(endpoint) => endpoint,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    let payload = json!({"program": id, "function": function, "args": args});
    start_call(
        host,
        round,
        turn,
        CallRequest {
            queued,
            handle,
            args: payload,
            tool_binding: false,
        },
        now,
    );
}

/// The route a recipe binds under this name.
fn route_of(turn: &Turn, name: &str) -> Option<crate::Handle> {
    turn.recipe
        .as_ref()?
        .routes
        .iter()
        .find(|(route, _)| route == name)
        .map(|(_, handle)| *handle)
}

/// The single place a macro intent meets the macro host.
fn macro_intent(host: &mut Host, round: &mut ModelRound, queued: &Queued, now: u64) {
    super::macro_host::handle_intent(host, round, queued, now);
}

/// The lifecycle verb a management line carries.
fn lifecycle_verb(line: &str) -> Option<&'static str> {
    let line = line.trim();
    if line == "+" || line.ends_with('+') {
        return Some("renew");
    }
    Some(match line.split_whitespace().next()? {
        "renew" => "renew",
        "pause" => "pause",
        "resume" => "resume",
        "stop" => "stop",
        "delete" => "delete",
        "copy" => "copy",
        "new" => "new",
        "fire" => "fire",
        _ => return None,
    })
}

fn lifecycle_allows(round: &ModelRound, verb: &str) -> bool {
    round.config.as_ref().is_none_or(|config| config.output.permits_lifecycle(verb))
}

fn lifecycle_allows_line(round: &ModelRound, line: &str) -> bool {
    let Some(config) = round.config.as_deref() else {
        return true;
    };
    if config.output.lifecycle.is_empty() {
        return true;
    }
    // `sleep` is a new-self child plus stop fire, so a declared lifecycle
    // allowlist must permit both constituent actions (or the explicit sleep
    // verb if a future config accepts it). It may never bypass NEW/COMMIT/
    // STOP grants; this is only the output allowlist.
    if line.trim().split_whitespace().next() == Some("sleep") {
        let has = |verb: &str| config.output.permits_lifecycle(verb);
        return has("sleep") || (has("new") && has("stop"));
    }
    lifecycle_verb(line).is_some_and(|verb| config.output.permits_lifecycle(verb))
}

/// A shared Functions name does not authorize all of its target forms.
/// Check the same entry that action_wire will send to the kernel.
fn allowed_action(list: &[String], effect: &Effect) -> bool {
    use crate::entries::Builtin;
    if list.is_empty() {
        return true;
    }
    match (effect.op, &effect.target) {
        (Op::Fill, IntentTarget::Point { .. }) => Builtin::FillAt.allowed_output(list),
        (Op::Fill, _) => Builtin::Type.allowed_output(list),
        (Op::Scroll, IntentTarget::Point { .. }) => Builtin::ScrollAt.allowed_output(list),
        (Op::Scroll, _) => Builtin::Scroll.allowed_output(list),
        (Op::DblClick, _) => Builtin::DblClick.allowed_output(list),
        (op, _) => list.iter().any(|name| name == op.name()),
    }
}

/// The kernel command of one effect. `Action` only deserializes, so this is
/// the wire form the kernel itself parses.
fn action_wire(effect: &Effect) -> Result<Value, String> {
    let text = || {
        effect
            .text
            .clone()
            .ok_or_else(|| format!("{} needs text", effect.op.name()))
    };
    let point = |x: i32, y: i32| json!({"x": x, "y": y});
    Ok(match (effect.op, &effect.target) {
        (Op::Click, IntentTarget::Point { x, y }) => json!({"click": point(*x, *y)}),
        (Op::Click, IntentTarget::Object { id }) => json!({"click_object": {"object": id}}),
        (Op::DblClick, IntentTarget::Point { x, y }) => json!({"dbl_click": point(*x, *y)}),
        (Op::DblClick, IntentTarget::Object { id }) => {
            json!({"dbl_click_object": {"object": id}})
        }
        (Op::Fill, IntentTarget::None) => json!({"type": {"text": text()?}}),
        (Op::Fill, IntentTarget::Point { x, y }) => {
            json!({"fill_at": {"x": x, "y": y, "text": text()?}})
        }
        (Op::Fill, IntentTarget::Object { id }) => {
            json!({"fill_object": {"object": id, "text": text()?}})
        }
        (Op::Press, _) => json!({"press": {"code": key_code(&text()?)?}}),
        (Op::KeyDown | Op::HoldKey, _) => json!({"hold_key": {"code": key_code(&text()?)?}}),
        (Op::KeyUp, _) => json!({"key_up": {"code": key_code(&text()?)?}}),
        (Op::HoldButton, _) => json!({"hold_button": {"button": text()?}}),
        (Op::Move, IntentTarget::Point { x, y }) => {
            json!({"move": {"x": x, "y": y, "restore": effect.restore}})
        }
        (Op::Scroll, IntentTarget::Object { id }) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll_object": {"object": id, "dx": dx, "dy": dy}})
        }
        (Op::Scroll, IntentTarget::Point { x, y }) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll_at": {"x": x, "y": y, "dx": dx, "dy": dy}})
        }
        (Op::Scroll, _) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll": {"dx": dx, "dy": dy}})
        }
        (Op::Hover, IntentTarget::Point { x, y }) => json!({"hover": point(*x, *y)}),
        (Op::Hover, IntentTarget::Object { id }) => json!({"hover_object": {"object": id}}),
        (Op::Focus, _) => json!({
            "focus": {"window": effect.window.unwrap_or_default(), "restore": effect.restore}
        }),
        (Op::VirtualClick, IntentTarget::Point { x, y }) => json!({
            "virtual_click": {"window": effect.window.unwrap_or_default(), "x": x, "y": y}
        }),
        (Op::Speak, _) => json!({"speak": {"text": text()?}}),
        (Op::Display, _) => json!({"display": {"text": text()?}}),
        (Op::Announce, _) => json!({"announce": {"text": text()?}}),
        (Op::Capture, _) => json!("capture"),
        (Op::Drag, IntentTarget::Drag { from_x, from_y, to_x, to_y }) => {
            json!({"drag": {"from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y}})
        }
        (Op::Drag, IntentTarget::DragObject { id, to_x, to_y }) => {
            json!({"drag_object": {"object": id, "to_x": to_x, "to_y": to_y}})
        }
        // A legacy one-target call must never guess the missing endpoint.
        (Op::Drag, _) => {
            return Err("drag needs a source and a destination; this command carries one".to_owned());
        }
        (Op::Any | Op::Track, _) => {
            return Err("this selector effect is delivered to the tool Trigger".to_owned());
        }
        (op, target) => {
            return Err(format!(
                "{} cannot act on {target:?}",
                op.name()
            ));
        }
    })
}

/// The Compact syntax of a sealed effect.
fn compact_text(effect: &Effect) -> Result<String, String> {
    match (effect.op, &effect.target) {
        (Op::Click, IntentTarget::Point { x, y }) => Ok(format!("C {x} {y};")),
        (Op::Speak, _) => effect
            .text
            .clone()
            .map(|text| format!("S {text};"))
            .ok_or_else(|| "speak needs text".to_owned()),
        (op, _) => Err(format!(
            "the compact protocol carries click, speak and listed macros, not {}",
            op.name()
        )),
    }
}

/// The symbol bound to a sealed effect.
fn symbol_code(round: &ModelRound, effect: &Effect) -> Result<char, String> {
    let wanted = IntentKind::Effect(effect.clone());
    round
        .symbols
        .iter()
        .find(|(_, kind)| *kind == wanted)
        .map(|(code, _)| *code)
        .ok_or_else(|| "no symbol is bound to this effect".to_owned())
}

fn scroll_of(text: &str) -> Result<(i32, i32), String> {
    let (dx, dy) = text
        .split_once(',')
        .ok_or_else(|| "scroll text is \"dx,dy\"".to_owned())?;
    let parse = |part: &str| {
        part.trim()
            .parse::<i32>()
            .map_err(|_| "scroll text is \"dx,dy\"".to_owned())
    };
    Ok((parse(dx)?, parse(dy)?))
}

/// The kernel key code of a key name, through the table the bridge uses.
fn key_code(name: &str) -> Result<u8, String> {
    let wanted = name.trim();
    (0u8..=255)
        .find(|code| {
            let known = super::device_bridge::key_name(*code);
            !known.starts_with("code:") && known.eq_ignore_ascii_case(wanted)
        })
        .ok_or_else(|| format!("unknown key name {wanted}"))
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
        Button::X1 => "x1",
        Button::X2 => "x2",
    }
}

/// The effect a bound symbol stands for, as the parser needs it.
pub fn effect_of_action(action: &Action) -> Option<Effect> {
    let effect = |op, target, text| Some(Effect::new(op, target, text, None));
    match action {
        Action::Click { x, y } => effect(Op::Click, IntentTarget::Point { x: *x, y: *y }, None),
        Action::ClickObject { object } => {
            effect(Op::Click, IntentTarget::Object { id: *object }, None)
        }
        Action::DblClick { x, y } => {
            effect(Op::DblClick, IntentTarget::Point { x: *x, y: *y }, None)
        }
        Action::DblClickObject { object } => {
            effect(Op::DblClick, IntentTarget::Object { id: *object }, None)
        }
        Action::Type { text } => effect(Op::Fill, IntentTarget::None, Some(text.clone())),
        Action::FillAt { x, y, text } => effect(
            Op::Fill,
            IntentTarget::Point { x: *x, y: *y },
            Some(text.clone()),
        ),
        Action::FillObject { object, text } => effect(
            Op::Fill,
            IntentTarget::Object { id: *object },
            Some(text.clone()),
        ),
        Action::Press { code } => effect(
            Op::Press,
            IntentTarget::None,
            Some(super::device_bridge::key_name(*code)),
        ),
        Action::KeyUp { code } => effect(
            Op::KeyUp,
            IntentTarget::None,
            Some(super::device_bridge::key_name(*code)),
        ),
        Action::HoldKey { code } => effect(
            Op::HoldKey,
            IntentTarget::None,
            Some(super::device_bridge::key_name(*code)),
        ),
        Action::HoldButton { button } => effect(
            Op::HoldButton,
            IntentTarget::None,
            Some(button_name(*button).to_owned()),
        ),
        Action::Move { x, y, restore } => {
            let mut effect = Effect::new(
                Op::Move,
                IntentTarget::Point { x: *x, y: *y },
                None,
                None,
            );
            effect.restore = *restore;
            Some(effect)
        }
        Action::Scroll { dx, dy } => effect(
            Op::Scroll,
            IntentTarget::None,
            Some(format!("{dx},{dy}")),
        ),
        Action::ScrollObject { object, dx, dy } => effect(
            Op::Scroll,
            IntentTarget::Object { id: *object },
            Some(format!("{dx},{dy}")),
        ),
        Action::ScrollAt { x, y, dx, dy } => effect(
            Op::Scroll,
            IntentTarget::Point { x: *x, y: *y },
            Some(format!("{dx},{dy}")),
        ),
        Action::Hover { x, y } => effect(Op::Hover, IntentTarget::Point { x: *x, y: *y }, None),
        Action::HoverObject { object } => {
            effect(Op::Hover, IntentTarget::Object { id: *object }, None)
        }
        Action::Focus { window, restore } => {
            let mut effect = Effect::new(Op::Focus, IntentTarget::None, None, None);
            effect.window = Some(*window);
            effect.restore = *restore;
            Some(effect)
        }
        Action::VirtualClick { window, x, y } => {
            let mut effect = Effect::new(
                Op::VirtualClick,
                IntentTarget::Point { x: *x, y: *y },
                None,
                None,
            );
            effect.window = Some(*window);
            Some(effect)
        }
        Action::Speak { text } => effect(Op::Speak, IntentTarget::None, Some(text.clone())),
        Action::Display { text } => effect(Op::Display, IntentTarget::None, Some(text.clone())),
        Action::Announce { text } => effect(Op::Announce, IntentTarget::None, Some(text.clone())),
        Action::Capture => effect(Op::Capture, IntentTarget::None, None),
        Action::Drag { from_x, from_y, to_x, to_y } => effect(
            Op::Drag,
            IntentTarget::Drag { from_x: *from_x, from_y: *from_y, to_x: *to_x, to_y: *to_y },
            None,
        ),
        Action::DragObject { object, to_x, to_y } if *object > 0 => effect(
            Op::Drag,
            IntentTarget::DragObject { id: *object, to_x: *to_x, to_y: *to_y },
            None,
        ),
        Action::ButtonUp { .. } | Action::DragObject { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Rights, Ring,
        contract::{
            TriggerConfig,
            config::{BlockKind, BlockSpec, ExternalSpec, SourceKind, TargetKind},
        },
        host::{HostDeps, ManualClock, testing::RecordingDevice},
        obs::EventBus,
        transport::testing::{ScriptedTransport, Step},
        triggers::Event,
    };
    use crate::stream_drain::Source as _;
    use std::sync::Arc;

    const NOW: u64 = 1_000_000;

    fn model(channel: &str) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec {
            channel: channel.to_owned(),
        });
        config.target.kind = TargetKind::Llm;
        config.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: "look at the screen".to_owned(),
            ..Default::default()
        }];
        config.limits.max_fires = Some(10);
        config.limits.expires_at_us = Some(1_000_000_000);
        config
    }

    /// A host whose model round is open on a stream that never ends.
    fn host() -> Host {
        host_with(vec![vec![Step::Block]])
    }

    /// The same host with a script for its one model round.
    fn host_with(scripts: Vec<Vec<Step>>) -> Host {
        let device = Arc::new(RecordingDevice::default());
        let transport = ScriptedTransport::new(scripts);
        let mut host = Host::new(
            crate::host::config::HostConfig::default(),
            HostDeps {
                device: device.clone(),
                output: Arc::new(crate::host::device_bridge::NullOutput),
                model: Some(Arc::new(transport)),
                bus: EventBus::default(),
                programs: Default::default(),
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(model("*")), NOW)
            .expect("the model instance is registered");
        host.register(1, Ring::Reactor, Rights::ALL, Arc::new(model("other")), NOW)
            .expect("the second instance is registered");
        host.deliver(Event::External, NOW);
        host
    }

    #[test]
    fn a_turn_the_kernel_refuses_ends_the_round_with_the_reason() {
        let mut host = host();
        assert_eq!(host.llm_rounds.len(), 1, "one model round is in flight");
        let mut round = host.llm_rounds.swap_remove(0);
        let id = round.id;
        let taken = host
            .kernel_mut()
            .take_stream_turn(round.stream)
            .expect("the turn of the open stream is taken");
        // The turn of another instance is not the one that was taken: the
        // kernel answers `Mismatch` and hands it back unchanged.
        let second = crate::Handle {
            kernel: host.kernel().id,
            slot: 1,
            generation: 1,
        };
        let other = host
            .kernel_mut()
            .trigger(
                second,
                Event::ExternalChannel {
                    channel: "other".to_owned(),
                },
                NOW,
                || true,
            )
            .expect("a turn of the second instance");
        assert_ne!(other.sequence, taken.sequence);
        give_back(&mut host, &mut round, other, NOW);
        // The round cannot close through its stream any more: it ended with
        // the reason, and the refused turn went back through the round table.
        assert_eq!(round.state, llm::ModelState::Done);
        let reason = round.aborted.clone().expect("the round says why it ended");
        assert!(
            reason.contains("not the one that was taken"),
            "{reason}"
        );
        assert!(host.round(id).is_none(), "the round is over");
        let events = host.bus().snapshot(0);
        assert!(
            events
                .iter()
                .any(|event| event.kind == crate::obs::EventKind::RoundAborted),
            "the round reported its end"
        );
        // The failed hand-back pinned nothing: the Trigger starts its next
        // round as usual.
        let model = host.harness().resolve("T1").expect("the model instance");
        assert!(
            host.kernel_mut()
                .trigger(model, Event::External, NOW + 1, || true)
                .is_some(),
            "the Trigger starts a next round after a Mismatch"
        );
    }

    #[test]
    fn the_turn_the_host_took_comes_back() {
        let mut host = host();
        let mut round = host.llm_rounds.swap_remove(0);
        let taken = host
            .kernel_mut()
            .take_stream_turn(round.stream)
            .expect("the turn of the open stream is taken");
        give_back(&mut host, &mut round, taken, NOW);
        // Nothing was refused: the round goes on and its stream answers again.
        assert!(round.aborted.is_none());
        assert!(host.round(round.id).is_some());
        assert!(
            host.kernel_mut().take_stream_turn(round.stream).is_ok(),
            "the turn is back in the kernel"
        );
    }

    /// A host with one live normal round which has already accepted one byte
    /// of model payload, and whose stream turn has been taken for an intent.
    fn round_with_reserved_payload() -> (Host, llm::ModelRound, crate::Turn) {
        let mut host = host_with(vec![vec![
            Step::Event(crate::transport::TransportEvent::TextDelta("x".to_owned())),
            // Keep the producer (and its sink) alive: dropping it right after
            // the event would close the source and release this reservation.
            Step::Block,
        ]]);
        let mut round = host.llm_rounds.swap_remove(0);
        let taken = host
            .kernel_mut()
            .take_stream_turn(round.stream)
            .expect("the turn of the open stream is taken");
        if round.queue.budget_reserved() == 0 {
            // `Host::deliver` drives once, so the scripted event may already
            // have been accepted by that pass. Only pull it ourselves when it
            // has not: then wait for the producer thread to enqueue it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                match round.queue.try_recv() {
                    Ok(Some(event)) => {
                        assert!(matches!(event, crate::transport::TransportEvent::TextDelta(_)));
                        break;
                    }
                    Ok(None) => {
                        assert!(std::time::Instant::now() < deadline, "the scripted event arrived");
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(_) => panic!("the scripted stream closed before its event arrived"),
                }
            }
        }
        assert_eq!(round.queue.budget_reserved(), 1);
        assert_eq!(host.normal_model_payload_reserved(), 1);
        assert_eq!(host.accepted_payload_reserved(), 1);
        (host, round, taken)
    }

    #[test]
    fn a_refused_turn_releases_the_accepted_normal_payload_reservation_once() {
        let (mut host, mut round, taken) = round_with_reserved_payload();
        let id = round.id;
        let second = crate::Handle {
            kernel: host.kernel().id,
            slot: 1,
            generation: 1,
        };
        let other = host
            .kernel_mut()
            .trigger(
                second,
                Event::ExternalChannel {
                    channel: "other".to_owned(),
                },
                NOW,
                || true,
            )
            .expect("a turn of the second instance");
        assert_ne!(other.sequence, taken.sequence);
        give_back(&mut host, &mut round, other, NOW);
        assert_eq!(round.state, llm::ModelState::Done);
        assert!(
            round
                .aborted
                .as_deref()
                .is_some_and(|reason| reason.contains("not the one that was taken")),
            "the failed hand-back says why: {:?}",
            round.aborted
        );
        assert!(host.round(id).is_none(), "the round is over");
        assert_eq!(
            round.queue.budget_reserved(),
            0,
            "the failed hand-back took the round's single-use reservation"
        );
        assert_eq!(
            host.normal_model_payload_reserved(),
            0,
            "the failed hand-back returns the normal pool"
        );
        assert_eq!(
            host.accepted_payload_reserved(),
            0,
            "the failed hand-back returns the Host total"
        );
        assert_eq!(host.payload_budget_snapshot()["total"]["reserved"], json!(0));
        // Repeating the release path is a no-op: the reservation was taken once.
        llm::release_normal_payload_budget(&mut host, &mut round);
        llm::release_normal_payload_budget(&mut host, &mut round);
        assert_eq!(host.normal_model_payload_reserved(), 0);
        assert_eq!(host.accepted_payload_reserved(), 0);
        assert_eq!(host.payload_budget_snapshot()["total"]["reserved"], json!(0));
    }

    #[test]
    fn an_in_place_turn_hand_back_keeps_the_reservation_until_the_round_releases_it() {
        let (mut host, mut round, taken) = round_with_reserved_payload();
        let id = round.id;
        give_back(&mut host, &mut round, taken, NOW);
        assert!(round.aborted.is_none(), "an in-place hand-back is not a failed one");
        assert!(host.round(id).is_some(), "the round is still live");
        assert_eq!(
            round.queue.budget_reserved(),
            1,
            "an in-place hand-back does not return the payload reservation"
        );
        assert_eq!(host.normal_model_payload_reserved(), 1);
        assert_eq!(host.accepted_payload_reserved(), 1);
        let again = host
            .kernel_mut()
            .take_stream_turn(round.stream)
            .expect("the turn is back in the kernel");
        // The round's normal end releases its reservation exactly once.
        llm::release_normal_payload_budget(&mut host, &mut round);
        assert_eq!(round.queue.budget_reserved(), 0);
        assert_eq!(host.normal_model_payload_reserved(), 0);
        assert_eq!(host.accepted_payload_reserved(), 0);
        llm::release_normal_payload_budget(&mut host, &mut round);
        llm::release_normal_payload_budget(&mut host, &mut round);
        assert_eq!(
            host.normal_model_payload_reserved(),
            0,
            "repeating the release neither underflows nor subtracts twice"
        );
        give_back(&mut host, &mut round, again, NOW);
        assert!(round.aborted.is_none(), "the in-place hand-back still succeeds");
        assert_eq!(host.accepted_payload_reserved(), 0);
        host.fail_round(id, "test cleanup", NOW);
    }


    /// The host's own authorization check in `start_call`, before it sets the
    /// call grant. The kernel refuses such a call as well, so the end-to-end
    /// case would pass without this line; the receipt says which of the two
    /// refused it.
    #[test]
    fn a_caller_without_the_signal_right_is_refused_by_the_host_itself() {
        let mut host = host_with(vec![vec![
            Step::Event(crate::transport::TransportEvent::FunctionArgsDone {
                call_id: "c1".to_owned(),
                name: "call".to_owned(),
                arguments: r#"{"to":"T2","args":{}}"#.to_owned(),
            }),
            Step::Event(crate::transport::TransportEvent::Completed { usage: None }),
        ]]);
        let model = host.harness().resolve("T1").expect("the model instance");
        // The caller's own right goes away before the round issues the call.
        assert!(host.kernel_mut().revoke(None, model, Rights::SIGNAL, |_, _, _| true));
        // The round is already in flight; drive it until it ends.
        for _ in 0..2_000 {
            if host.llm_rounds.is_empty() {
                break;
            }
            host.step(NOW);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let refused: Vec<_> = host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| {
                event.kind == crate::obs::EventKind::Other("intent.refused".to_owned())
            })
            .collect();
        assert!(
            refused.iter().any(|event| event.data["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("not authorized for this Trigger"))),
            "the host refused the call itself: {refused:?}"
        );
    }
}
