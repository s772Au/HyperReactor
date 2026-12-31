//! Host wiring for published macros: model publication, version-pinned
//! grants, character bindings for lower Rings and scheduled step execution.
//!
//! All macro steps meet the same live permission and resource checks as a
//! round: program and signal steps go through the kernel, effects get their
//! own local kernel effect stream, and model steps use the configured
//! transport under shared admission/RPM and the macro's absolute wall
//! deadline. A pending model stream lives in `MacroInvocation::pending_models`
//! and is drained with `try_recv` only, so `Host::step` never waits for a
//! model reply.
use super::{Host, intents::Queued, llm::ModelRound};
use super::payload_budget::{PayloadBudgetRefusal, PayloadPool};
use super::device_bridge::{MacroEffectOrigin, MacroEffectTerminal};
use super::round::{MacroOrigin, RoundId, RoundOriginHint};
use crate::{
    Handle, Kernel, Rights, Turn,
    contract::perm::Level,
    input::Button,
    macros::{
        Capability, CancelReason, DataScope, EffectRequest, InvocationId, MacroDef,
        MacroBudget, MacroLifetime, ModelRequest, Outcome, Principal,
        ProgramRequest, ResolvedTarget, RightsSpec, SignalRequest, Step, StepBody,
        StepError, StepHost, StepTicket, Submission, TargetRequest, ValueTemplate, ValueType,
        intrinsic_rights,
    },
    obs::EventKind,
    signals::{Poll, Reply},
    tools::{Action, Error as ToolsError, Status, Stream},
    transport::{CancelToken, EventSink, ModelRequest as HttpRequest, TransportEvent, event_payload_size},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
};

/// Most transport events one pending model stream drains in one host pass.
/// Each pending stream of a macro invocation gets its own allowance, so one
/// invocation can drain up to `pending_models.len() * MODEL_EVENTS_PER_PASS`
/// events in one pass (concurrent invocations add up). There is no
/// per-invocation or global 256-event cap. A `Host::step` may run several pump
/// passes, so its total is this per-pass bound times the passes it runs. A
/// flood stays in that stream's receiver for the next pass: the work is finite
/// per stream and the host never waits.
const MODEL_EVENTS_PER_PASS: usize = 256;

/// Maximum payload bytes accepted from one transport event of a macro model
/// step. The bound covers all event payload-bearing variants: text/reasoning
/// deltas, function-argument call-id/name/delta/done strings, failed error text,
/// item values, other event/data and provider usage JSON. Oversize rejects the
/// pending step; it is never truncated into a successful result.
pub const MODEL_EVENT_MAX_BYTES: u64 = 1024 * 1024;

/// PHASE124 upstream macro-lane EventSink bounds: nonblocking bounded channel
/// (never waits for the Host). At most 4096 queued events per stream; one
/// upstream event payload <=8MiB (oversize >1MiB is still accepted here so the
/// existing downstream per-event/precall typed limits stay authoritative);
/// queued payload bytes <=9MiB = full 8MiB per-call valid nonterminal payload
/// plus up to 1MiB terminal usage/error. All valid macro responses admitted by
/// downstream caps fit; overflow closes the stream immediately, wakes Host,
/// and surfaces as a fixed typed failed step, never silent success.
pub const MODEL_EVENT_QUEUE_CAPACITY: usize = 4096;
pub const MODEL_EVENT_QUEUE_MAX_EVENT_BYTES: u64 = MODEL_CALL_PAYLOAD_MAX_BYTES;
pub const MODEL_EVENT_QUEUE_MAX_BYTES: u64 = MODEL_CALL_PAYLOAD_MAX_BYTES + MODEL_EVENT_MAX_BYTES;

/// Maximum cumulative non-terminal payload bytes (text, reasoning, tool
/// arguments, item/other structural payloads) accepted for one pending macro
/// model child call. Crossing it cancels/drops that stream and fails the step;
/// already collected partial text is never settled or committed.
pub const MODEL_CALL_PAYLOAD_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Host-wide accepted non-terminal payload budget shared by every pending macro
/// model child call in this Host, across all invocations and their streams.
/// A reservation is charged atomically when an event is accepted and released
/// when that call finishes, fails, is cancelled or its receiver is disposed.
/// 12MiB = one full per-call cap (8MiB) plus bounded headroom for concurrent
/// peers: a single noisy call cannot consume the whole shared budget and
/// starve every unrelated pending call. This is per Host/MacroRunner, not a
/// process-global or cross-host static pool.
pub const MODEL_GLOBAL_PAYLOAD_MAX_BYTES: u64 = 12 * 1024 * 1024;

/// One character the host has bound to a macro version for a Trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroBinding {
    pub code: char,
    pub id: String,
    pub version: u32,
    pub label: String,
}

/// One effect a macro step handed to the kernel and still waits for.
struct PendingEffect {
    ticket: StepTicket,
    stream: Stream,
    op: String,
}

struct PendingCall {
    ticket: StepTicket,
    reply: Reply,
}

/// One model step whose request has not finished yet.
///
/// The stream lives on the macro invocation instead of on the host driver's
/// call stack: `pump` only drains it with `try_recv`, at most
/// `MODEL_EVENTS_PER_PASS` events per pass for this stream (each pending
/// stream has its own allowance), and settles the runner step with the
/// collected result. The absolute deadline is fixed when the step is accepted;
/// deltas, empty deltas and a waiting admission lane never move it.
struct PendingModel {
    ticket: StepTicket,
    step: String,
    /// The runner's invocation cancellation token (grant, version, caller,
    /// emergency stop).
    cancel: crate::macros::cancel::Token,
    /// The rights the caller held when the step was accepted; every pass
    /// rechecks that it still holds them with `INFERENCE`.
    rights: Rights,
    /// Absolute host deadline in microseconds.
    deadline_us: u64,
    /// A model lane held in the kernel's admission ledger, when configured.
    lease: Option<u64>,
    /// The request to send once shared quota admits it; taken on stream start.
    launch: Option<Box<ModelLaunch>>,
    /// The open transport stream, once started.
    stream: Option<PendingModelStream>,
    /// Text collected from `TextDelta` events so far.
    text: String,
    /// Payload bytes accepted for this child call so far (non-terminal events).
    /// Bounded by MODEL_CALL_PAYLOAD_MAX_BYTES; on overflow the step fails.
    payload_bytes: u64,
    /// Bytes currently reserved in this Host's shared macro payload budget for
    /// this call. Equal to payload_bytes while live; release exactly once when
    /// the stream/pending entry is disposed.
    reserved_bytes: u64,
    /// The provider's own usage object from `Completed`, when delivered.
    usage: Option<Value>,
}

/// What is sent when the shared model quota admits a waiting step.
struct ModelLaunch {
    http: HttpRequest,
    /// Data for `macro.model.request`, emitted when the request really leaves.
    event: Value,
}

/// The receiving side of one in-flight macro model stream.
struct PendingModelStream {
    receiver: Receiver<TransportEvent>,
    backlog: Arc<AtomicUsize>,
    cancel: CancelToken,
    closed: Arc<AtomicBool>,
    /// Bounded upstream queue payload bytes; released as Host receives events.
    queued_bytes: Arc<AtomicU64>,
    /// Set when EventSink refused an upstream event (count/per-event/queued-byte).
    overflowed: Arc<AtomicBool>,
}

fn approval_revoked(runner: &crate::macros::MacroRunner, inv: &MacroInvocation) -> bool {
    runner
        .get(&inv.id, inv.version)
        .is_some_and(|entry| entry.is_approval_revoked())
}

/// Wait only when every invocation is blocked on model events or
/// a known pool refund. Other work retains its existing drive.
pub(super) fn next_wake_us(host: &Host, now: u64) -> Option<u64> {
    let soon = now.saturating_add(1);
    let mut wake = None;
    for inv in &host.macro_invocations {
        if inv.pending_models.is_empty()
            || !inv.effects.is_empty()
            || !inv.calls.is_empty()
            || approval_revoked(&host.macro_runner, inv)
            || !host.macro_runner.waiting_for_steps(inv.invocation, inv.pending_models.len())
        {
            return Some(soon);
        }
        for model in &inv.pending_models {
            if model.deadline_us <= now
                || model.cancel.cancelled()
                || !host.kernel().permits(inv.caller_source, model.rights | Rights::INFERENCE)
            {
                return Some(soon);
            }
            let mut due = model.deadline_us;
            if let Some(stream) = &model.stream {
                if stream.backlog.load(Ordering::SeqCst) != 0 || stream.closed.load(Ordering::SeqCst) {
                    return Some(soon);
                }
            } else if let Some(refund) = host.kernel().admission.as_ref()
                .and_then(|a| a.model_pool_refund(inv.caller_source, now))
            {
                due = due.min(refund);
            } else {
                return Some(soon);
            }
            wake = Some(wake.map_or(due, |at: u64| at.min(due)));
        }
    }
    wake
}

/// The join keys a macro step acquired while it ran. Emitted on progress and
/// completion events so one step can be tied to its stream, device ticket and
/// spawned program/signal child round.
#[derive(Clone, Debug, Default)]
struct StepTrace {
    id: String,
    ticket: Option<u64>,
    stream: Option<Stream>,
    child_round: Option<u64>,
    child_rounds: Vec<u64>,
    /// Provider usage receipt of a model step, when `Completed` carried one.
    usage: Option<Value>,
}

/// One in-flight macro invocation started by a model round or by a direct
/// macro target round. `queued` is `Some` only when the invocation is the
/// answer to a model's `macro`/`A id` intent.
pub struct MacroInvocation {
    invocation: InvocationId,
    caller_round: RoundId,
    /// Top-level round of the chain that invoked this macro.
    root_round: RoundId,
    caller_source: Handle,
    caller_turn: Turn,
    queued: Option<Queued>,
    id: String,
    version: u32,
    def: Arc<MacroDef>,
    effects: Vec<PendingEffect>,
    /// Next invocation-local effect ordinal. Unlike `effects.len()` this is
    /// independent of which accepted effects have already reached a terminal
    /// state, so a settled effect is never renumbered or reused within one
    /// invocation. A new invocation (including a retry) starts again at 1.
    next_effect_id: u64,
    calls: Vec<PendingCall>,
    /// Model steps whose transport stream is open or waiting for shared quota.
    pending_models: Vec<PendingModel>,
    /// Serialized outbound payload bytes this invocation has charged to its
    /// effective `data_scope.max_bytes` ceiling.
    bytes_used: u64,
    started_us: u64,
    /// Per-step join keys, indexed like `def.steps`.
    step_trace: Vec<StepTrace>,
    /// Latest instant at which a device effect of this invocation reached a
    /// terminal state; `None` until one does (or when there are no effects).
    device_end_us: Option<u64>,
    /// Whether one of this invocation's own effect streams settled with an
    /// uncertain device receipt. Set only from that stream's bridge outcome;
    /// concurrent invocations of the same caller never share this flag.
    uncertain: bool,
    /// Typed accepted-payload ledger refusal that failed one of this
    /// invocation's model steps; emitted additively as `payload_budget` on
    /// `macro.finished` (and on the direct macro caller's `round.aborted`).
    payload_budget_refusal: Option<PayloadBudgetRefusal>,
}

impl Host {
    /// IDs of macro write-ahead descriptors whose live work is still present.
    /// Used by checkpoint snapshots to prune settled descriptors.
    pub(crate) fn checkpoint_macro_active_journal_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for inv in &self.macro_invocations {
            ids.push(format!("macro:invocation:{}", inv.invocation.get()));
            for m in &inv.pending_models {
                ids.push(format!("macro:model_step:{}:{}:{}", inv.invocation.get(), m.step, m.ticket.get()));
            }
        }
        ids
    }

    /// Coarse macro_invocation descriptors to include when no granular journal
    /// item covers that invocation. Metadata is richer than the legacy shape;
    /// epoch is the stable invocation id.
    pub(crate) fn checkpoint_macro_generic_items(&self) -> Vec<crate::checkpoint::PendingItem> {
        self.macro_invocations.iter().enumerate().map(|(index, inv)| crate::checkpoint::PendingItem {
            kind: "macro_invocation".to_owned(),
            id: format!("invocation#{index}"),
            round: Some(inv.caller_round.get()),
            trigger: Some(super::recovery::hc(inv.caller_source)),
            round_root: Some(inv.root_round.get()),
            macro_id: Some(inv.id.clone()),
            macro_version: Some(inv.version),
            epoch: Some(inv.invocation.get()),
        }).collect()
    }
}

/// Drive the macro side of one model intent. `define` publishes or binds,
/// `macro` starts an invocation whose receipt is delivered when it settles.
pub fn handle_intent(host: &mut Host, round: &mut ModelRound, queued: &Queued, now: u64) {
    // A model's own assembled image evidence (or the tighter of it and
    // inherited evidence) must fence the management intent too. llm::start
    // refreshes caller_twin after merging so this is the same live evidence as
    // the stream Turn. Refuse before define/publish side effects or invocation
    // creation: otherwise a stale image could start an otherwise ungated
    // Macro model/effect step. Validity on an evidence-free round is not taint.
    if round.caller_twin.has_frame_evidence()
        && !host.turn_frame_evidence_live(&round.caller_twin, now)
    {
        round.refuse(queued, "stale_frame_evidence");
        return;
    }
    match queued.intent.kind.clone() {
        crate::host::intent::IntentKind::Publish { spec } => publish_spec(host, round, queued, &spec, now),
        crate::host::intent::IntentKind::Define {
            target,
            code,
            steps,
        } => publish_legacy(host, round, queued, &target, &code, &steps, now),
        crate::host::intent::IntentKind::Macro { id, args } => {
            invoke(host, round, queued, &id, &args, now)
        }
        _ => {}
    }
}

/// The published version a direct macro target names on this round.
///
/// An explicit version is pinned and never silently follows a newer one; an
/// older unretired version stays reachable when the pinned version is the one
/// asked for. A null version takes the highest version that has not been
/// retired, including a version whose approval was later revoked: the invoke
/// path then refuses that exact version with the approval reason instead of
/// silently falling back to an older one. Publication, grants, expiry and
/// approval of the chosen version are rechecked by `runner.invoke`.
fn direct_version(
    runner: &crate::macros::MacroRunner,
    name: &str,
    requested: Option<u64>,
) -> Result<u32, String> {
    match requested {
        Some(version) => {
            let Ok(v) = u32::try_from(version) else {
                return Err(format!("unknown macro `{name}` v{version}: no such published version"));
            };
            match runner.get(name, v) {
                None => Err(format!("unknown macro `{name}` v{version}: no such published version")),
                Some(entry) if entry.is_retired() => Err(format!("macro `{name}` v{version} is retired")),
                Some(_) => Ok(v),
            }
        }
        None => {
            let all = runner.registry().versions(name);
            let latest = all
                .iter()
                .copied()
                .filter(|version| runner.get(name, *version).is_some_and(|entry| !entry.is_retired()))
                .max();
            match latest {
                Some(version) => Ok(version),
                None if all.is_empty() => Err(format!("macro `{name}` has no published version")),
                None => Err(format!("macro `{name}` has no unretired version")),
            }
        }
    }
}

/// Record one outcome for the Trigger and return the same JSON to emit.
fn direct_outcome(
    id: &str,
    numeric_id: u64,
    requested: Option<u64>,
    version: Option<u32>,
    round: super::round::RoundId,
    kind: &str,
    reason: Option<&str>,
    outcome: Option<&str>,
) -> Value {
    let mut value = json!({
        "id": id,
        "numeric_id": numeric_id,
        "requested_version": requested,
        "version": version,
        "kind": kind,
        "round": round.get(),
        "direct": true,
    });
    if let Some(reason) = reason {
        value["reason"] = json!(reason);
    }
    if let Some(outcome) = outcome {
        value["outcome"] = json!(outcome);
    }
    value
}

/// Start a direct macro target round. The round's turn stays in the round
/// table; a twin invokes the published macro through the same MacroRunner,
/// grant store, approval gate, budgets and step host as a model's `macro`
/// intent. No model round is created unless the macro itself declares a model
/// step.
pub fn start_direct(
    host: &mut Host,
    round: super::round::RoundId,
    numeric_id: u64,
    requested: Option<u64>,
    now: u64,
) {
    let Some(caller) = host.rounds.get_mut(round).and_then(|state| state.turn.take()) else {
        host.fail_round(round, "the direct macro round lost its turn", now);
        return;
    };
    let caller_source = caller.source();
    let name = numeric_id.to_string();
    let version = match direct_version(host.macro_runner(), &name, requested) {
        Ok(version) => version,
        Err(reason) => {
            if let Some(state) = host.rounds.get_mut(round) {
                state.turn = Some(caller);
            }
            let result = direct_outcome(&name, numeric_id, requested, None, round, "refused", Some(&reason), None);
            host.macro_results.insert(caller_source, result.clone());
            host.bus.emit(
                now,
                EventKind::Other("macro.refused".to_owned()),
                Some(caller_source),
                Some(round.get()),
                result,
            );
            host.fail_round(round, &format!("direct macro refused: {reason}"), now);
            return;
        }
    };
    // A direct target has no argument field: it always passes the empty map.
    // Required parameters are refused by bind_args before an invocation exists.
    let args = Value::Object(Map::new());
    match host.macro_runner_mut().invoke(&caller, &name, version, args, now) {
        Ok(invocation) => {
            let Some(def) = host.macro_runner().get(&name, version).map(|entry| entry.def.clone()) else {
                if let Some(state) = host.rounds.get_mut(round) {
                    state.turn = Some(caller);
                }
                host.fail_round(round, "the published macro disappeared before it started", now);
                return;
            };
            let twin = caller.twin();
            if let Some(state) = host.rounds.get_mut(round) {
                state.phase = super::round::Phase::Executing;
                state.timeline.sent_us = Some(now);
                state.turn = Some(caller);
            }
            let step_trace: Vec<StepTrace> = def
                .steps
                .iter()
                .map(|step| StepTrace {
                    id: step.id.clone(),
                    ..StepTrace::default()
                })
                .collect();
            host.macro_invocations.push(MacroInvocation {
                invocation,
                caller_round: round,
                root_round: round,
                caller_source,
                caller_turn: twin,
                queued: None,
                id: name.clone(),
                version,
                def,
                effects: Vec::new(),
                next_effect_id: 1,
                calls: Vec::new(),
                pending_models: Vec::new(),
                bytes_used: 0,
                started_us: now,
                step_trace,
                device_end_us: None,
                uncertain: false,
                payload_budget_refusal: None,
            });
            let item = crate::checkpoint::PendingItem {
                kind: "macro_invocation".to_owned(),
                id: format!("macro:invocation:{}", invocation.get()),
                round: Some(round.get()),
                trigger: Some(super::recovery::hc(caller_source)),
                round_root: Some(round.get()),
                macro_id: Some(name.clone()),
                macro_version: Some(version),
                epoch: Some(invocation.get()),
            };
            host.checkpoint_record_dispatch(item, now);
            host.bus.emit(
                now,
                EventKind::Other("macro.invoked".to_owned()),
                Some(caller_source),
                Some(round.get()),
                json!({
                    "invocation": invocation.get(),
                    "id": name,
                    "version": version,
                    "caller": format!("T{}", caller_source.slot() + 1),
                    "args": [],
                    "direct": true,
                    "caller_round": round.get(),
                }),
            );
        }
        Err(reject) => {
            if let Some(state) = host.rounds.get_mut(round) {
                state.turn = Some(caller);
            }
            let reason = reject.to_string();
            let result = direct_outcome(
                &name,
                numeric_id,
                requested,
                Some(version),
                round,
                "refused",
                Some(&reason),
                Some(&format!("{reject:?}")),
            );
            host.macro_results.insert(caller_source, result.clone());
            host.bus.emit(
                now,
                EventKind::Other("macro.refused".to_owned()),
                Some(caller_source),
                Some(round.get()),
                result,
            );
            host.fail_round(round, &format!("direct macro refused: {reason}"), now);
        }
    }
}

/// Resolve a Trigger name used by a publication (`T2`, `self`).
fn resolve_target(host: &Host, round: &ModelRound, name: &str) -> Result<Handle, String> {
    if name == "self" {
        return Ok(round.source);
    }
    host.harness()
        .resolve(name)
        .map_err(|_| format!("unknown Trigger `{name}`"))
}

fn parse_bind(spec: Option<&Value>) -> Result<Option<(String, char)>, String> {
    let Some(value) = spec else {
        return Ok(None);
    };
    let target = value
        .get("target")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bind.target must name a Trigger".to_owned())?
        .to_owned();
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphanumeric())
        .ok_or_else(|| "bind.code must be one ASCII letter or digit".to_owned())?;
    Ok(Some((target, code)))
}

fn parse_grants(spec: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = spec else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| "grant must be an array of Trigger names".to_owned())?;
    let mut out = Vec::new();
    for item in items {
        let name = item
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "grant entries must be Trigger names".to_owned())?;
        if !out.iter().any(|known| known == name) {
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

fn publish_spec(
    host: &mut Host,
    round: &mut ModelRound,
    queued: &Queued,
    spec: &Value,
    now: u64,
) {
    let Some(def_value) = spec.get("macro").cloned() else {
        round.refuse(queued, "define needs a `macro` definition object");
        return;
    };
    let def: MacroDef = match serde_json::from_value(def_value) {
        Ok(def) => def,
        Err(error) => {
            round.refuse(queued, &format!("invalid macro definition: {error}"));
            return;
        }
    };
    let bind = match parse_bind(spec.get("bind")) {
        Ok(bind) => bind,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    let grants = match parse_grants(spec.get("grant")) {
        Ok(grants) => grants,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    let label = spec.get("label").and_then(Value::as_str).map(str::to_owned);
    finish_publish(host, round, queued, def, bind, grants, label, now, false);
}

fn publish_legacy(
    host: &mut Host,
    round: &mut ModelRound,
    queued: &Queued,
    target: &str,
    code: &str,
    steps: &[Value],
    now: u64,
) {
    let Some(character) = code.chars().next().filter(|c| c.is_ascii_alphanumeric()) else {
        round.refuse(queued, "define code must be one ASCII letter or digit");
        return;
    };
    let target_handle = match resolve_target(host, round, target) {
        Ok(handle) => handle,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    if steps.is_empty() {
        // With no steps the old command withdraws the binding and retires the
        // version bound to it. A character never silently points at nothing.
        let Some((id, version)) = host
            .macro_bindings
            .get(&target_handle)
            .and_then(|list| list.iter().find(|b| b.code == character))
            .map(|b| (b.id.clone(), b.version))
        else {
            round.refuse(queued, &format!("no macro is bound to `{character}` on `{target}`"));
            return;
        };
        if let Some(list) = host.macro_bindings.get_mut(&target_handle) {
            list.retain(|b| b.code != character);
        }
        let _ = host.macro_runner_mut().retire(None, &id, version, now);
        refresh_symbols(host, target_handle, now);
        host.bus.emit(
            now,
            EventKind::Other("macro.withdrawn".to_owned()),
            Some(round.source),
            Some(round.id.get()),
            json!({"id": id, "version": version, "target": target, "code": character.to_string()}),
        );
        round.pure_view = false;
        round.tool_result(
            queued,
            json!({"withdrawn": true, "id": id, "version": version, "target": target, "code": character.to_string()}),
        );
        return;
    }
    let id = format!("{target}.{character}");
    let version = host
        .macro_runner()
        .registry()
        .versions(&id)
        .into_iter()
        .max()
        .unwrap_or(0)
        + 1;
    let def = match legacy_def(&id, version, target, character, steps) {
        Ok(def) => def,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    finish_publish(
        host,
        round,
        queued,
        def,
        Some((target.to_owned(), character)),
        vec![target.to_owned()],
        None,
        now,
        true,
    );
}

/// Whether a macro id is allowed to be bound, granted to or offered on one
/// target Trigger. A non-empty `output.macros` list is always an allowlist.
/// An empty list means "unrestricted" only for the historical normal tier;
/// when the host's pure-macro policy is active on the recipe it means **no
/// macro at all**. The recipe flag survives later `tg set` edits and rebinds,
/// so clearing the editable contract list cannot turn a pure-macro Trigger
/// back into an unrestricted one.
fn macro_allowed(host: &Host, handle: Handle, id: &str) -> bool {
    let Some(config) = host.kernel().config(handle) else {
        // Legacy slots have no contract configuration or host policy.
        return true;
    };
    if !config.output.macros.is_empty() {
        return config.output.macros.iter().any(|name| name == id);
    }
    !host.kernel().macro_only(handle)
}

fn finish_publish(
    host: &mut Host,
    round: &mut ModelRound,
    queued: &Queued,
    mut def: MacroDef,
    bind: Option<(String, char)>,
    grants: Vec<String>,
    label: Option<String>,
    now: u64,
    legacy: bool,
) {
    // Resolve every named Trigger before anything is published: a typo in
    // the grant list must not leave a half-published version behind.
    let bind_handle = match &bind {
        Some((target, _)) => match resolve_target(host, round, target) {
            Ok(handle) => Some(handle),
            Err(reason) => {
                round.refuse(queued, &reason);
                return;
            }
        },
        None => None,
    };
    let mut grant_handles: Vec<(Handle, String)> = Vec::new();
    for name in &grants {
        match resolve_target(host, round, name) {
            Ok(handle) => {
                if !grant_handles.iter().any(|(known, _)| *known == handle) {
                    grant_handles.push((handle, name.clone()));
                }
            }
            Err(reason) => {
                round.refuse(queued, &reason);
                return;
            }
        }
    }
    // A bind is a grant: the target must be able to invoke the version it is
    // advertised (no menu entry may be dead on arrival). Explicit `grant`
    // entries keep their existing meaning; the bind target is added once.
    if let (Some((target_name, _)), Some(handle)) = (&bind, bind_handle)
        && !grant_handles.iter().any(|(known, _)| *known == handle)
    {
        grant_handles.push((handle, target_name.clone()));
    }
    // Host-side risk policy: an author's `high_risk: false` does not make a
    // data-entry, key, drag or externally visible effect low risk.
    let mut upgraded = Vec::new();
    for step in &mut def.steps {
        if let StepBody::Effect(effect) = &mut step.body
            && risky_op(&effect.op)
            && !effect.high_risk
        {
            effect.high_risk = true;
            upgraded.push(effect.op.clone());
        }
    }
    if legacy {
        let any_high = def.steps.iter().any(|step| {
            matches!(&step.body, StepBody::Effect(effect) if effect.high_risk)
        });
        if any_high {
            def.effects.allow_high_risk = true;
        }
    }
    let id = def.id.clone();
    let version = def.version;
    let ring = def.ring;
    let required_rights = def.required_rights.rights();
    let caller = round.caller_twin.twin();
    let publisher = Principal::Trigger(caller.source());
    let publisher_ring = match caller.ring() {
        crate::Ring::System => crate::contract::config::Ring::System,
        crate::Ring::Supervisor => crate::contract::config::Ring::Supervisor,
        crate::Ring::Reactor => crate::contract::config::Ring::Reactor,
    };
    if publisher_ring == crate::contract::config::Ring::Reactor
        || !crate::contract::perm::may_create(publisher_ring, def.ring)
    {
        round.refuse(
            queued,
            &format!(
                "macro publish refused: {}",
                crate::macros::Reject::RingNotAllowed {
                    caller: publisher_ring,
                    macro_ring: def.ring,
                }
            ),
        );
        return;
    }
    // D2: a publisher cannot lend the macro rights it does not hold itself.
    // The required set is the union of every step's rights enforced by the
    // macro compiler, so covering it also covers every action and resource
    // the version may touch. This applies equally to a Ring 0 approver.
    if !host.kernel().permits(caller.source(), Rights::default()) {
        round.refuse(queued, "macro publish refused: the publishing instance is gone");
        return;
    }
    let missing: Vec<&'static str> = Capability::ALL
        .iter()
        .filter(|cap| {
            required_rights.contains(cap.rights())
                && !host.kernel().permits(caller.source(), cap.rights())
        })
        .map(|cap| cap.as_str())
        .collect();
    if !missing.is_empty() {
        round.refuse(
            queued,
            &format!(
                "macro publish refused: publisher lacks the rights required by the macro: {}",
                missing.join(", ")
            ),
        );
        return;
    }
    // F1: an empty allowlist on a pure-macro target is not unrestricted. The

    // check also covers every explicit grant target (the bind target is

    // checked in its own block below so its refusal keeps the bind-specific

    // wording) before any version is published, granted or bound.

    for (handle, name) in &grant_handles {

        if Some(*handle) == bind_handle {

            continue;

        }

        if host.kernel().config(*handle).is_some() && !macro_allowed(host, *handle, &id) {

            round.refuse(

                queued,

                &format!(

                    "macro publish refused: macro `{id}` is not in the output.macros allowlist of grant target `{name}`"

                ),

            );

            return;

        }

    }

    let bind_label = bind.as_ref().map(|_| {
        label.unwrap_or_else(|| {
            if legacy {
                id.clone()
            } else {
                format!("{id} v{version}")
            }
        })
    });
    // D5: the character binding must fit the target's live Symbols recipe
    // before a version is published or any grant is issued. Static symbols
    // and other macro bindings are part of that check.
    if let (Some((target_name, code)), Some(handle), Some(label)) =
        (&bind, bind_handle, &bind_label)
    {
        // G-10: a Symbols character carries no arguments. Binding a macro
        // that requires one would make every call fail on missing arguments,
        // so refuse the binding before publishing or granting it. Parameters
        // with defaults stay callable with empty args; required ones need the
        // functions macro tool (which accepts args).
        if let Some(required) = def.params.iter().find(|param| param.required) {
            round.refuse(
                queued,
                &format!(
                    "bind `{target_name}` code `{code}` refused: macro `{id}` requires parameter `{}`; a Symbols character passes no arguments (use the functions macro tool or give the parameter a default)",
                    required.name
                ),
            );
            return;
        }
        // G-09/F1: only macros the target's own policy allows may be advertised
        // or bound to it. A non-empty allowlist is enforced before publication;
        // an empty one is fail-closed when the recipe carries the pure-macro
        // host policy and keeps its historical unrestricted meaning only on
        // the normal tier.
        if !macro_allowed(host, handle, &id) {
            round.refuse(
                queued,
                &format!(
                    "bind `{target_name}` code `{code}` refused: macro `{id}` is not in the target's output.macros allowlist{}",
                    if host.kernel().config(handle).is_some_and(|config| config.output.macros.is_empty()) {
                        " (a pure-macro target with an empty allowlist allows no macro)"
                    } else {
                        ""
                    }
                ),
            );
            return;
        }
        let mut proposed = Vec::new();
        if let Some(existing) = host.macro_bindings.get(&handle) {
            for binding in existing.iter().filter(|b| b.code != *code) {
                if let Some(published) = host
                    .macro_runner()
                    .get(&binding.id, binding.version)
                    && !published.is_approval_revoked()
                    && host
                        .macro_runner()
                        .grants()
                        .check_use(Principal::Trigger(handle), &binding.id, binding.version)
                        .is_some()
                    && macro_allowed(host, handle, &binding.id)
                {
                    proposed.push(crate::prompt::Offer::SymbolMacro {
                        code: binding.code,
                        id: binding.id.clone(),
                        version: binding.version,
                        label: binding.label.clone(),
                        rights: published.def.required_rights.rights(),
                    });
                }
            }
        }
        proposed.push(crate::prompt::Offer::SymbolMacro {
            code: *code,
            id: id.clone(),
            version,
            label: label.clone(),
            rights: required_rights,
        });
        if let Err(error) = host
            .kernel()
            .validate_symbol_macro_offers(handle, &proposed)
        {
            round.refuse(
                queued,
                &format!("bind `{target_name}` code `{code}` refused: {error}"),
            );
            return;
        }
    }
    if let Err(error) = host.macro_runner_mut().publish(Some(&caller), def, now) {
        round.refuse(queued, &format!("macro publish refused: {error}"));
        return;
    }
    // The host makes the publisher the manager of the version it wrote, so
    // it can issue use grants and retire its own version; Ring2 can only use.
    let _manage = host.macro_runner_mut().grant(
        None,
        publisher,
        &id,
        version,
        Level::Manage,
        now,
    );
    let mut issued = Vec::new();
    let mut failure: Option<String> = None;
    for (handle, name) in &grant_handles {
        let issued_by_caller = *handle != caller.source();
        let issuer = issued_by_caller.then_some(&caller);
        match host.macro_runner_mut().grant(
            issuer,
            Principal::Trigger(*handle),
            &id,
            version,
            Level::Use,
            now,
        ) {
            Ok(_) => issued.push(name.clone()),
            Err(error) => {
                failure = Some(format!("grant to `{name}` refused: {error}"));
                break;
            }
        }
    }
    if let Some(reason) = failure {
        // Roll the half-finished publication back: the version is retired and
        // no character points at it.
        let _ = host.macro_runner_mut().retire(None, &id, version, now);
        round.refuse(queued, &reason);
        return;
    }
    let mut bound = None;
    if let (Some((target_name, code)), Some(handle), Some(label)) =
        (&bind, bind_handle, bind_label.clone())
    {
        let old_list = host.macro_bindings.get(&handle).cloned().unwrap_or_default();
        let mut new_list = old_list.clone();
        new_list.retain(|b| b.code != *code);
        new_list.push(MacroBinding {
            code: *code,
            id: id.clone(),
            version,
            label,
        });
        host.macro_bindings.insert(handle, new_list);
        if !refresh_symbols(host, handle, now) {
            if old_list.is_empty() {
                host.macro_bindings.remove(&handle);
            } else {
                host.macro_bindings.insert(handle, old_list);
            }
            let _ = host.macro_runner_mut().retire(None, &id, version, now);
            let _ = refresh_symbols(host, handle, now);
            round.refuse(
                queued,
                &format!("bind `{target_name}` code `{code}` refused: the symbol table could not be updated"),
            );
            return;
        }
        bound = Some(json!({"target": target_name, "code": code.to_string()}));
    }
    host.bus.emit(
        now,
        EventKind::Other("macro.published".to_owned()),
        Some(round.source),
        Some(round.id.get()),
        json!({
            "id": id,
            "version": version,
            "ring": format!("{ring:?}"),
            "publisher": format!("T{}", round.source.slot() + 1),
            "required_rights": required_rights_debug(required_rights),
            "policy_upgraded": upgraded,
            "bind": bound,
            "grants": issued,
        }),
    );
    for holder in &issued {
        host.bus.emit(
            now,
            EventKind::Other("macro.granted".to_owned()),
            Some(round.source),
            Some(round.id.get()),
            json!({"id": id, "version": version, "holder": holder, "level": "use"}),
        );
    }
    let receipt = json!({
        "id": id,
        "version": version,
        "bind": bound,
        "grants": issued,
        "policy_upgraded": upgraded,
    });
    // A successful macro publication is a real control action; refused ones
    // return above without touching the pure-observation fuse.
    round.pure_view = false;
    round.tool_result(queued, receipt);
}

fn required_rights_debug(rights: Rights) -> Vec<&'static str> {
    Capability::ALL
        .iter()
        .filter(|c| rights.contains(c.rights()))
        .map(|c| c.as_str())
        .collect()
}

/// Refresh one Trigger's bound macro menu. Only versions that still have a
/// live approval state and a live use grant for this Trigger are advertised.
fn refresh_symbols(host: &mut Host, handle: Handle, _now: u64) -> bool {
    let bindings = host.macro_bindings.get(&handle).cloned().unwrap_or_default();
    let holder = Principal::Trigger(handle);
    let mut offers = Vec::new();
    for binding in bindings {
        // F1: re-evaluate the whole policy on every refresh. A pure-macro
        // recipe whose editable output.macros list was cleared (or changed)
        // must never fall back to unrestricted; its existing bindings simply
        // stop being offered until a live allowlist names them again.
        if !macro_allowed(host, handle, &binding.id) {
            continue;
        }
        if let Some(published) = host.macro_runner().get(&binding.id, binding.version)
            && !published.is_approval_revoked()
            && host
                .macro_runner()
                .grants()
                .check_use(holder, &binding.id, binding.version)
                .is_some()
        {
            offers.push(crate::prompt::Offer::SymbolMacro {
                code: binding.code,
                id: binding.id.clone(),
                version: binding.version,
                label: binding.label.clone(),
                rights: published.def.required_rights.rights(),
            });
        }
    }
    host.kernel_mut().set_symbol_macro_offers(handle, offers)
}

/// Refresh every Trigger that has macro bindings. Called before model rounds
/// are assembled so withdrawn approvals or grants leave the menu at once.
/// Refresh the single `run` tool menu of one locked Ring 2 selector recipe.
/// The ops are version-pinned authorized macro ids: an id from the current
/// output.macros allowlist whose newest live, unretired, approval-live version
/// still has a live use grant for this Trigger. No grant, no op; editing the
/// allowlist or revoking a grant removes the op from the next round. In-flight
/// rounds keep their snapshot and revalidate the grant at invocation.
pub(super) fn refresh_selector(host: &mut Host, handle: Handle) -> bool {
    if !host.kernel().macro_selector(handle) {
        return false;
    }
    let Some(ids) = host.kernel().config(handle).map(|config| config.output.macros.clone()) else {
        return false;
    };
    let holder = Principal::Trigger(handle);
    let mut ops: Vec<String> = Vec::new();
    for id in ids {
        if !macro_allowed(host, handle, &id) {
            continue;
        }
        let mut versions = host.macro_runner().registry().versions(&id);
        versions.sort_unstable();
        for version in versions.into_iter().rev() {
            let live = host.macro_runner().get(&id, version).is_some_and(|entry| {
                // `run {"op":...}` carries no arguments: a macro with a
                // required parameter can never be called from this tier, so it
                // is not advertised (mirrors the Symbols binding refusal).
                !entry.is_retired()
                    && !entry.is_approval_revoked()
                    && entry.def.params.iter().all(|param| !param.required)
            });
            if live
                && host
                    .macro_runner()
                    .grants()
                    .check_use(holder, &id, version)
                    .is_some()
            {
                ops.push(format!("{id}@{version}"));
                break;
            }
        }
    }
    if host.kernel_mut().set_macro_selector_ops(handle, &ops) {
        true
    } else {
        // Never leave a previous menu behind when the refreshed ops are
        // malformed; the empty list is always a valid fail-closed menu.
        host.kernel_mut().set_macro_selector_ops(handle, &[]);
        false
    }
}

fn trigger_has_usable_macro_local(
    host: &Host,
    handle: Handle,
    config: &crate::contract::TriggerConfig,
) -> bool {
    let holder = Principal::Trigger(handle);
    let allowlist = &config.output.macros;
    host.macro_runner()
        .grants()
        .list_all(holder)
        .into_iter()
        .filter(|grant| grant.level == Level::Use)
        .any(|grant| {
            let allowed =
                allowlist.is_empty() || allowlist.iter().any(|name| name == &grant.macro_id);
            allowed
                && host
                    .macro_runner()
                    .get(&grant.macro_id, grant.version)
                    .is_some_and(|entry| !entry.is_retired() && !entry.is_approval_revoked())
        })
}

fn core_allowed_matches(
    host: &Host,
    handle: Handle,
    ring: crate::Ring,
    config: &crate::contract::TriggerConfig,
    existing: &BTreeSet<String>,
) -> bool {
    let base = crate::host::assembly::BASE_CORE_TOOLS;
    let enabled = host.enabled_core_tools();
    let has_view = host.kernel().permits(handle, Rights::VIEW) && config.view.enabled;
    let has_macro = enabled.contains("macro") && trigger_has_usable_macro_local(host, handle, config);
    let has_any = host.tool_handle("any").is_some();
    let has_track = host.tool_handle("track").is_some();
    let has_program = !host.programs().is_empty();
    let is_reactor = ring == crate::Ring::Reactor;

    for &name in base {
        if name == "view" && !has_view {
            continue;
        }
        if !existing.contains(name) {
            return false;
        }
    }
    for name in enabled {
        let s = name.as_str();
        if (is_reactor && (s == "define" || s == "trace")) || (s == "macro" && !has_macro) {
            continue;
        }
        if !existing.contains(s) {
            return false;
        }
    }
    if has_any && !existing.contains("any") {
        return false;
    }
    if has_track && !existing.contains("track") {
        return false;
    }
    if has_program && !existing.contains("program") {
        return false;
    }
    for name in existing {
        let s = name.as_str();
        if is_reactor && (s == "define" || s == "trace") {
            return false;
        }
        if s == "view" {
            if !has_view {
                return false;
            }
            continue;
        }
        if s == "macro" {
            if !has_macro {
                return false;
            }
            continue;
        }
        let known = base.contains(&s)
            || enabled.contains(s)
            || (has_any && s == "any")
            || (has_track && s == "track")
            || (has_program && s == "program");
        if !known {
            return false;
        }
    }
    true
}

pub(super) fn refresh_all(host: &mut Host, now: u64) {
    if !host.macro_bindings.is_empty() {
        let handles: Vec<Handle> = host.macro_bindings.keys().copied().collect();
        for handle in handles {
            let _ = refresh_symbols(host, handle, now);
        }
    }
    let selectors: Vec<Handle> = {
        let kernel = host.kernel();
        kernel
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                (slot.state != crate::State::Vacant && slot.config.is_some()).then(|| {
                    let handle = Handle {
                        kernel: kernel.id,
                        slot: index,
                        generation: slot.generation,
                    };
                    kernel.macro_selector(handle).then_some(handle)
                })?
            })
            .collect()
    };
    for handle in selectors {
        let _ = refresh_selector(host, handle);
    }
    refresh_core_menus(host);
}

/// Recompute each live model Trigger's offered core tool set. Installed
/// handlers are filtered by Ring and protocol; `macro` is present only while
/// this Trigger holds a usable live use grant. Runs before every new request
/// is assembled (the same call points as the symbol menu refresh) so a grant,
/// its revocation or a retired version changes the very next menu.
fn refresh_core_menus(host: &mut Host) {
    let dirty: Vec<(Handle, crate::Ring, crate::inference::Protocol)> = {
        let kernel = host.kernel();
        let mut updates = Vec::new();
        for (index, slot) in kernel.slots.iter().enumerate() {
            if slot.state == crate::State::Vacant {
                continue;
            }
            let Some(config) = slot.config.as_deref() else {
                continue;
            };
            if !crate::host::assembly::is_model(config) {
                continue;
            }
            let handle = Handle {
                kernel: kernel.id,
                slot: index,
                generation: slot.generation,
            };
            let protocol = crate::host::assembly::protocol_of(config);
            let existing = slot.recipe.as_ref().and_then(|r| r.core_allowed.as_deref());
            let unchanged = match existing {
                Some(set) if protocol != crate::inference::Protocol::Functions => set.is_empty(),
                Some(set) => core_allowed_matches(host, handle, slot.ring, config, set),
                None => false,
            };
            if !unchanged {
                updates.push((handle, slot.ring, protocol));
            }
        }
        updates
    };
    for (handle, ring, protocol) in dirty {
        let allowed = crate::host::assembly::allowed_core_names(host, handle, ring, protocol);
        let _ = host
            .kernel_mut()
            .set_core_allowed(handle, Arc::new(allowed));
    }
}

/// Whether the host's risk policy treats an operation as high risk whatever
/// the author declared. Data entry, key presses, drags and speech/messages
/// can leave the sandbox or change another system's state; clicks, pointer
/// moves, scrolling, focus, capture and HUD display stay low risk here.
fn risky_op(op: &str) -> bool {
    matches!(
        op,
        "fill" | "type" | "fill_at" | "press" | "key_down" | "key_up" | "hold_key"
            | "hold_button" | "button_up" | "drag" | "announce" | "speak" | "any" | "track"
    )
}

fn effect_resources(op: &str) -> Vec<&'static str> {
    match op {
        "speak" => vec!["voice"],
        "display" => vec!["hud"],
        "announce" => vec!["voice", "hud"],
        "capture" => vec!["view"],
        "virtual_click" => vec!["virtual"],
        "any" | "track" => vec!["hid", "view"],
        _ => vec!["hid"],
    }
}

fn capabilities_for(op: &str) -> Result<Vec<Capability>, String> {
    let Some(spec) = intrinsic_rights(op) else {
        return Err(format!("unknown macro effect op `{op}`"));
    };
    Ok(spec.bits().to_vec())
}

/// Translate the legacy `define target code steps` shape into a versioned
fn legacy_def(
    id: &str,
    version: u32,
    target: &str,
    code: char,
    steps: &[Value],
) -> Result<MacroDef, String> {
    let mut out: Vec<Step> = Vec::new();
    let mut actions: Vec<String> = Vec::new();
    let mut resources: Vec<String> = Vec::new();
    let mut rights_all: Vec<Capability> = Vec::new();
    let mut effect_count = 0u32;
    let mut program_count = 0u32;
    let mut used_ids: HashSet<String> = HashSet::new();
    let total_steps = steps.len();
    for (index, value) in steps.iter().enumerate() {
        let mut object = value
            .as_object()
            .ok_or_else(|| format!("macro step {index} is not an object"))?
            .clone();
        // `after` is the one step-level field the legacy shorthand carries
        // beside its operation. Everything else (ids, outputs, branches,
        // parameters) needs the rich definition shape and is refused instead
        // of being silently dropped.
        let after_raw = object.remove("after");
        if object.len() != 1 {
            return Err(format!(
                "macro step {index} must carry exactly one operation and an optional `after` list; use the full macro form for ids, outputs, branches or other fields"
            ));
        }
        let (op, params) = object.iter().next().ok_or_else(|| "empty macro step".to_owned())?;
        let after = legacy_after(after_raw.as_ref(), index, total_steps)?;
        let step_id = format!("s{index}");
        used_ids.insert(step_id.clone());
        let step = match op.as_str() {
            "program" => {
                let program = params
                    .get("program")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("program step {index} needs a program"))?
                    .to_owned();
                let function = params
                    .get("function")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let args = params.get("args").cloned().unwrap_or(json!([]));
                program_count += 1;
                rights_all.push(Capability::Run);
                rights_all.push(Capability::Signal);
                Step {
                    id: step_id,
                    after,
                    output: None,
                    rights: RightsSpec::new([Capability::Run, Capability::Signal]),
                    body: StepBody::Program(crate::macros::ProgramStep {
                        program,
                        function,
                        args: ValueTemplate::new(args),
                    }),
                }
            }
            "signal" => {
                let to = params
                    .get("to")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("signal step {index} needs a route"))?
                    .to_owned();
                let payload = params.get("payload").cloned().unwrap_or(Value::Null);
                rights_all.push(Capability::Signal);
                Step {
                    id: step_id,
                    after,
                    output: None,
                    rights: RightsSpec::new([Capability::Signal]),
                    body: StepBody::Signal(crate::macros::SignalStep {
                        route: ValueTemplate::new(Value::String(to)),
                        payload: ValueTemplate::new(payload),
                    }),
                }
            }
            "wait" => {
                return Err(
                    "a legacy `wait` step is not supported; wait for a previous step with `after` instead, or use the full macro form"
                        .to_owned(),
                );
            }
            "click" | "dblclick" | "fill" | "press" | "key_down" | "key_up" | "move"
            | "set" | "scroll" | "hover" | "hold_key" | "hold_button" | "focus"
            | "virtual_click" | "speak" | "display" | "announce" | "capture" => {
                let op = if op == "set" { "click" } else { op.as_str() };
                let caps = capabilities_for(op)?;
                for cap in &caps {
                    if !rights_all.contains(cap) {
                        rights_all.push(*cap);
                    }
                }
                if !actions.iter().any(|known| known == op) {
                    actions.push(op.to_owned());
                }
                for resource in effect_resources(op) {
                    let resource = resource.to_owned();
                    if !resources.contains(&resource) {
                        resources.push(resource);
                    }
                }
                effect_count += 1;
                Step {
                    id: step_id,
                    after,
                    output: None,
                    rights: RightsSpec::new(caps),
                    body: StepBody::Effect(crate::macros::EffectStep {
                        op: op.to_owned(),
                        target: None,
                        args: ValueTemplate::new(params.clone()),
                        resources: effect_resources(op).into_iter().map(str::to_owned).collect(),
                        high_risk: false,
                    }),
                }
            }
            other => {
                return Err(format!(
                    "macro step operation `{other}` is not supported in the legacy shape; use the full macro form"
                ));
            }
        };
        out.push(step);
    }
    let mut return_id = "done".to_owned();
    while used_ids.contains(&return_id) {
        return_id.push('_');
    }
    let all_ids: Vec<String> = out.iter().map(|s| s.id.clone()).collect();
    out.push(Step {
        id: return_id,
        after: all_ids,
        output: None,
        rights: RightsSpec::default(),
        body: StepBody::Return(crate::macros::ReturnStep {
            value: ValueTemplate::new(Value::Bool(true)),
        }),
    });
    let _ = (target, code);
    Ok(MacroDef {
        id: id.to_owned(),
        version,
        name: format!("{id} v{version}"),
        description: String::new(),
        owner: "ring1".to_owned(),
        ring: crate::contract::config::Ring::Supervisor,
        params: Vec::new(),
        returns: ValueType::Bool,
        steps: out,
        effects: crate::macros::EffectScope {
            actions,
            resources,
            max_effects: effect_count,
            allow_high_risk: false,
        },
        data_scope: DataScope {
            services: Vec::new(),
            origins: Vec::new(),
            denied_origins: Vec::new(),
            read_only: false,
            max_bytes: None,
        },
        budget: MacroBudget {
            max_model_rounds: 0,
            max_program_calls: program_count,
            max_effects: effect_count,
            max_wall_ms: 5_000,
            max_steps: (steps.len() + 1) as u32,
        },
        lifetime: MacroLifetime::default(),
        required_rights: RightsSpec::new(rights_all),
    })
}

/// Resolve the `after` list of one legacy step to macro step ids. Integers are
/// zero-based indexes into the legacy `steps` array; strings are the macro
/// step ids `s0`, `s1`, ... that the same list compiles to. Invalid references
/// are refused here with a reason; self references and cycles reach the macro
/// compiler, which refuses the publication as `StepCycle`.
fn legacy_after(
    raw: Option<&Value>,
    index: usize,
    total: usize,
) -> Result<Vec<String>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let items = raw.as_array().ok_or_else(|| {
        format!("macro step {index} `after` must be an array of earlier step indexes or ids")
    })?;
    if items.len() > 32 {
        return Err(format!("macro step {index} `after` lists more than 32 dependencies"));
    }
    let mut after = Vec::with_capacity(items.len());
    for item in items {
        let reference = if let Some(number) = item.as_u64() {
            let number = usize::try_from(number).map_err(|_| {
                format!("macro step {index} `after` names unknown step index {number}")
            })?;
            if number >= total {
                return Err(format!(
                    "macro step {index} `after` names unknown step index {number}: the legacy steps list has {total} step(s), indexes start at 0"
                ));
            }
            number
        } else if let Some(text) = item.as_str() {
            let digits = text.strip_prefix('s').unwrap_or("");
            let parsed = (!digits.is_empty())
                .then(|| digits.parse::<usize>().ok())
                .flatten();
            match parsed {
                Some(number) if number < total => number,
                _ => {
                    return Err(format!(
                        "macro step {index} `after` names unknown step `{text}`: legacy references are zero-based step indexes or ids s0..s{}; use the full macro form for arbitrary step ids",
                        total.saturating_sub(1)
                    ));
                }
            }
        } else {
            return Err(format!(
                "macro step {index} `after` entries must be zero-based step indexes or ids like `s0`, got {item}"
            ));
        };
        let target = format!("s{reference}");
        if !after.contains(&target) {
            after.push(target);
        }
    }
    Ok(after)
}

fn adapt_args(def: &MacroDef, args: &[Value]) -> Result<Value, String> {
    if args.is_empty() {
        return Ok(json!({}));
    }
    let mut out = Map::new();
    for (index, value) in args.iter().enumerate() {
        let Some(param) = def.params.get(index) else {
            return Err(format!("macro takes {} argument(s), got {}", def.params.len(), args.len()));
        };
        out.insert(param.name.clone(), value.clone());
    }
    Ok(Value::Object(out))
}

fn invoke(
    host: &mut Host,
    round: &mut ModelRound,
    queued: &Queued,
    raw_id: &str,
    args: &[Value],
    now: u64,
) {
    let Some((id, requested_version)) = super::parser::macro_reference(raw_id) else {
        round.refuse(queued, "invalid macro id or version");
        return;
    };
    let version = requested_version.or_else(|| {
        host.macro_runner()
            .registry()
            .versions(id)
            .into_iter()
            .filter(|v| {
                host.macro_runner()
                    .get(id, *v)
                    .is_some_and(|entry| !entry.is_retired())
            })
            .max()
    });
    let Some(version) = version else {
        round.refuse(queued, &format!("unknown macro `{id}`: no version is published"));
        return;
    };
    let Some(entry) = host.macro_runner().get(id, version) else {
        round.refuse(queued, &format!("unknown macro `{id}` v{version}"));
        return;
    };
    // The editable snapshot of this round and the current host policy both
    // have to allow the id. The snapshot check preserves the historical normal
    // tier semantics; the current-policy check (F1) is what makes an edited or
    // in-flight stale menu unable to invoke a macro after a pure-macro target's
    // output.macros allowlist was cleared: the locked recipe turns the empty
    // list into "no macro", not "unrestricted".
    let allowed_by_round = round
        .config
        .as_deref()
        .is_none_or(|config| {
            config.output.macros.is_empty() || config.output.macros.iter().any(|name| name == id)
        });
    if !allowed_by_round || !macro_allowed(host, round.source, id) {
        round.refuse(queued, &format!("macro {id} is not allowed in this round"));
        return;
    }
    // A locked selector round may only choose an op that was actually in its
    // advertised run menu (id@version). The menu snapshot pins the version;
    // the live use grant, allowlist and retirement are still rechecked below.
    if let Some(recipe) = round.caller_twin.recipe.as_ref()
        && recipe.macro_only
        && recipe.protocol() == crate::inference::Protocol::Functions
        && !recipe.routes.iter().any(|(op, _)| op == raw_id)
    {
        round.refuse(queued, &format!("operation `{raw_id}` is not in this selector round's menu"));
        return;
    }
    let def = entry.def.clone();
    let args_value = match adapt_args(&def, args) {
        Ok(value) => value,
        Err(reason) => {
            round.refuse(queued, &reason);
            return;
        }
    };
    let caller = round.caller_twin.twin();
    let invocation = match host
        .macro_runner_mut()
        .invoke(&caller, id, version, args_value, now)
    {
        Ok(id) => id,
        Err(error) => {
            round.refuse(queued, &format!("macro `{id}` v{version} refused: {error}"));
            return;
        }
    };
    let root_round = host.rounds.get(round.id).map_or(round.id, |state| state.root_round);
    let step_trace: Vec<StepTrace> = def
        .steps
        .iter()
        .map(|step| StepTrace {
            id: step.id.clone(),
            ..StepTrace::default()
        })
        .collect();
    // An accepted macro invocation is a real action; refusal returns above.
    round.pure_view = false;
    host.macro_invocations.push(MacroInvocation {
        invocation,
        caller_round: round.id,
        root_round,
        caller_source: round.source,
        caller_turn: caller,
        queued: Some(queued.clone()),
        id: id.to_owned(),
        version,
        def,
        effects: Vec::new(),
        next_effect_id: 1,
        calls: Vec::new(),
        pending_models: Vec::new(),
        bytes_used: 0,
        started_us: now,
        step_trace,
        device_end_us: None,
        uncertain: false,
        payload_budget_refusal: None,
    });
    let item = crate::checkpoint::PendingItem {
        kind: "macro_invocation".to_owned(),
        id: format!("macro:invocation:{}", invocation.get()),
        round: Some(round.id.get()),
        trigger: Some(super::recovery::hc(round.source)),
        round_root: Some(root_round.get()),
        macro_id: Some(id.to_owned()),
        macro_version: Some(version),
        epoch: Some(invocation.get()),
    };
    host.checkpoint_record_dispatch(item, now);
    round.pending_macros.insert(queued.intent.seq);
    host.bus.emit(
        now,
        EventKind::Other("macro.invoked".to_owned()),
        Some(round.source),
        Some(round.id.get()),
        json!({
            "invocation": invocation.get(),
            "id": id,
            "version": version,
            "caller": format!("T{}", round.source.slot() + 1),
            "args": args_value_for_event(args),
            "origin": "macro",
            "root_round": root_round.get(),
            "parent_round": round.id.get(),
            "started_us": now,
            "direct": false,
            "caller_round": round.id.get(),
        }),
    );
}

fn args_value_for_event(args: &[Value]) -> Value {
    Value::Array(args.to_vec())
}

/// Stop every macro invocation started by one round. Its outcome becomes
/// `Cancelled`; effects already on the device settle once and are never
/// submitted again.
pub fn cancel_round(host: &mut Host, round_id: super::round::RoundId, _reason: &str, now: u64) {
    let ids: Vec<InvocationId> = host
        .macro_invocations
        .iter()
        .filter(|inv| inv.caller_round == round_id)
        .map(|inv| inv.invocation)
        .collect();
    cancel_ids(host, &ids, CancelReason::CallerCancelled, now);
}

/// Cancel every macro invocation. Called by the emergency stop path.
pub fn cancel_all(host: &mut Host, _reason: &str, now: u64) {
    let ids: Vec<InvocationId> = host
        .macro_invocations
        .iter()
        .map(|inv| inv.invocation)
        .collect();
    cancel_ids(host, &ids, CancelReason::Host, now);
}

fn cancel_ids(host: &mut Host, ids: &[InvocationId], reason: CancelReason, now: u64) {
    for id in ids {
        let _ = host.macro_runner_mut().cancel(*id, reason, now);
    }
    let streams: Vec<Stream> = host
        .macro_invocations
        .iter()
        .filter(|invocation| ids.contains(&invocation.invocation))
        .flat_map(|invocation| invocation.effects.iter().map(|effect| effect.stream))
        .collect();
    for stream in streams {
        let _ = host.kernel_mut().abort_stream(stream, now);
        host.bridge_mut().cancel_pending_for(stream);
    }
    // Pending model streams are cancelled here, synchronously with the
    // invocation: waiting for the next pump would leave the transport running
    // after an emergency stop, grant revoke or approval withdrawal. Their
    // admission lanes are returned too.
    let mut cancels: Vec<CancelToken> = Vec::new();
    let mut leases: Vec<u64> = Vec::new();
    let mut released_payload = 0u64;
    for invocation in &mut host.macro_invocations {
        if !ids.contains(&invocation.invocation) {
            continue;
        }
        for mut model in invocation.pending_models.drain(..) {
            // This eager cancellation path drains pending models directly
            // instead of calling dispose_pending_model; release each call's
            // shared-budget reservation here too so cancel/estop cannot leak.
            released_payload = released_payload.saturating_add(model.reserved_bytes);
            model.reserved_bytes = 0;
            if let Some(stream) = &model.stream {
                cancels.push(stream.cancel.clone());
            }
            if let Some(lease) = model.lease.take() {
                leases.push(lease);
            }
        }
    }
    host.payload_budget.release(PayloadPool::Macro, released_payload);
    for cancel in cancels {
        cancel.cancel();
    }
    for lease in leases {
        let _ = host.kernel_mut().release_model_lease(lease);
    }
}

/// Snapshot of the caller's live permissions for one scheduler call.
struct HostAuthority {
    caller: Handle,
    alive: bool,
    bits: Vec<(Rights, bool)>,
}

impl crate::macros::Authority for HostAuthority {
    fn permits(&self, caller: Handle, bits: Rights) -> bool {
        if caller != self.caller || !self.alive {
            return false;
        }
        for (bit, held) in &self.bits {
            if bits.contains(*bit) && !*held {
                return false;
            }
        }
        true
    }
}

fn snapshot_authority(kernel: &Kernel, caller: Handle) -> HostAuthority {
    let alive = kernel.permits(caller, Rights::default());
    let bits = Capability::ALL
        .iter()
        .map(|cap| (cap.rights(), alive && kernel.permits(caller, cap.rights())))
        .collect();
    HostAuthority { caller, alive, bits }
}

/// One step's join keys as they appear in a `macro.step` entry. Missing values
/// are omitted rather than invented: a pure kernel step has no stream or child
/// round, and a step rejected before submission has no ticket either.
fn step_entry_json(trace: Option<&StepTrace>, id: &str, phase: &str, status: Option<String>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_owned(), json!(id));
    map.insert("phase".to_owned(), json!(phase));
    if let Some(status) = status {
        map.insert("status".to_owned(), json!(status));
    }
    if let Some(trace) = trace {
        if let Some(ticket) = trace.ticket {
            map.insert("step_ticket".to_owned(), json!(ticket));
        }
        if let Some(stream) = trace.stream {
            let (kernel, sequence) = stream.parts();
            map.insert("stream".to_owned(), json!([kernel, sequence]));
        }
        if let Some(usage) = &trace.usage {
            map.insert("usage".to_owned(), usage.clone());
        }
        if let Some(child) = trace.child_round {
            map.insert("child_round".to_owned(), json!(child));
        }
        if !trace.child_rounds.is_empty() {
            map.insert("child_rounds".to_owned(), json!(trace.child_rounds));
        }
    }
    Value::Object(map)
}

fn emit_progress(
    host: &Host,
    runner: &crate::macros::MacroRunner,
    id: InvocationId,
    progress: &crate::macros::Progress,
    now: u64,
) {
    if progress.started.is_empty() && progress.finished.is_empty() {
        return;
    }
    let report = runner.report(id);
    let status = |step: &str| -> Option<String> {
        report
            .as_ref()
            .and_then(|r| r.steps.iter().find(|record| record.id == step))
            .map(|record| format!("{:?}", record.status))
    };
    let Some(invocation) = host
        .macro_invocations
        .iter()
        .find(|inv| inv.invocation == id)
    else {
        return;
    };
    let trace = |step: &str| invocation.step_trace.iter().find(|trace| trace.id == step);
    let entries: Vec<Value> = progress
        .started
        .iter()
        .map(|step| step_entry_json(trace(step), step, "started", status(step)))
        .chain(
            progress
                .finished
                .iter()
                .map(|step| step_entry_json(trace(step), step, "finished", status(step))),
        )
        .collect();
    host.bus.emit(
        now,
        EventKind::Other("macro.step".to_owned()),
        None,
        None,
        json!({
            "invocation": id.get(),
            "origin": "macro",
            "root_round": invocation.root_round.get(),
            "parent_round": invocation.caller_round.get(),
            "started": progress.started,
            "finished": progress.finished,
            "entries": entries,
        }),
    );
}

/// Stop a pending model step: optionally cancel its transport token, return
/// its admission lane, and drop the receiver so later transport events can
/// never reach the host or settle anything again.
fn dispose_pending_model(host: &mut Host, model: &mut PendingModel, cancel_stream: bool) {
    // Release this call's own global accepted-payload reservation on every exit
    // (success, per-event/per-call/global failure, timeout/cancel, disconnect,
    // receiver disposal). Never touch another pending call's reservation.
    let reserved = std::mem::take(&mut model.reserved_bytes);
    host.payload_budget.release(PayloadPool::Macro, reserved);
    if cancel_stream && let Some(stream) = &model.stream {
        stream.cancel.cancel();
    }
    if let Some(lease) = model.lease.take() {
        let _ = host.kernel_mut().release_model_lease(lease);
    }
    model.stream = None;
    model.launch = None;
}

/// Try to move a waiting model step onto the shared model-quota ledger and
/// open its transport stream. Returns whether the step is streaming now.
/// Never blocks: a refused lane leaves the request waiting for a later pass.
fn admit_pending_model(
    host: &mut Host,
    model: &mut PendingModel,
    now: u64,
    owner: Handle,
    caller_round: RoundId,
) -> bool {
    if model.stream.is_some() {
        return true;
    }
    // Includes retries from a shared quota wait and the first attempt
    // after durable write-ahead. Leave cancellation to the outer Host.
    if host.stop_requested() || model.launch.is_none() || host.model.is_none() {
        return false;
    }
    if model.lease.is_none() {
        match host.kernel_for_admission().try_acquire_model_lease(owner, now) {
            Ok(Some(lease)) => model.lease = Some(lease),
            // No admission is configured: the request is unlimited.
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    let Some(launch) = model.launch.take() else {
        return false;
    };
    let transport = host
        .model
        .clone()
        .expect("the model transport was checked present above");
    let cancel = CancelToken::new();
    // EventSink wakes the resident loop when an event arrives and when the
    // last sender closes; the host only ever polls the receiver with
    // `try_recv`.
    let stop = host.stop_handle();
    let (sink, receiver, backlog, closed) = EventSink::new_bounded(
        move || stop.wake(), MODEL_EVENT_QUEUE_CAPACITY, MODEL_EVENT_QUEUE_MAX_EVENT_BYTES, MODEL_EVENT_QUEUE_MAX_BYTES,
    );
    let queued_bytes = sink.queued_bytes();
    let overflowed = sink.overflowed();
    if host.stop_requested() {
        model.launch = Some(launch);
        return false;
    }
    transport.stream_into(launch.http, cancel.clone(), sink);
    host.macro_model_requests = host.macro_model_requests.saturating_add(1);
    host.bus.emit(
        now,
        EventKind::Other("macro.model.request".to_owned()),
        Some(owner),
        Some(caller_round.get()),
        launch.event,
    );
    model.stream = Some(PendingModelStream {
        receiver,
        backlog,
        cancel,
        closed,
        queued_bytes,
        overflowed,
    });
    true
}


struct PayloadByteCounter { bytes: u64, limit: u64, exceeded: bool }
impl std::io::Write for PayloadByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.bytes.saturating_add(buf.len() as u64);
        if next > self.limit { self.exceeded = true; return Err(std::io::Error::other("macro model payload byte limit")); }
        self.bytes = next;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// Serialized JSON byte length of one payload value, stopping as soon as the
/// limit is exceeded and never allocating a second serialized copy.
fn json_payload_bytes(value: &Value, limit: u64) -> Option<u64> {
    let mut counter = PayloadByteCounter { bytes: 0, limit, exceeded: false };
    match serde_json::to_writer(&mut counter, value) { Ok(()) => Some(counter.bytes), Err(_) => None }
}

/// Size one transport event payload in bytes. Strings use UTF-8 byte length
/// (multibyte characters count their actual bytes, never chars/truncation).
/// Returns None when any payload field makes this single event exceed limit.
fn event_payload_bytes(event: &TransportEvent, limit: u64) -> Option<u64> {
    let string_bytes = |text: &str| text.len() as u64;
    let combined = |parts: &[u64]| -> Option<u64> {
        let total = parts.iter().fold(0u64, |sum, part| sum.saturating_add(*part));
        (total <= limit).then_some(total)
    };
    match event {
        TransportEvent::TextDelta(text) | TransportEvent::ReasoningDelta(text) => combined(&[string_bytes(text)]),
        TransportEvent::FunctionArgsDelta { call_id, delta } => combined(&[string_bytes(call_id), string_bytes(delta)]),
        TransportEvent::FunctionArgsDone { call_id, name, arguments } => combined(&[string_bytes(call_id), string_bytes(name), string_bytes(arguments)]),
        TransportEvent::ItemAdded(value) | TransportEvent::ItemDone(value) => json_payload_bytes(value, limit),
        TransportEvent::Completed { usage: Some(usage) } => json_payload_bytes(usage, limit),
        TransportEvent::Completed { usage: None } | TransportEvent::Cancelled => Some(0),
        TransportEvent::Failed { error } => combined(&[string_bytes(error)]),
        TransportEvent::Other { event, data } => {
            let name = string_bytes(event);
            if name > limit { return None; }
            let data = json_payload_bytes(data, limit)?;
            combined(&[name, data])
        }
    }
}

/// Drain and settle the pending model steps of one macro invocation without
/// ever waiting for the transport. Every pending stream gets its own
/// `MODEL_EVENTS_PER_PASS` allowance in this pass, so one invocation can drain
/// up to `pending_models.len() * MODEL_EVENTS_PER_PASS` events here (concurrent
/// invocations add their own bounds); there is no per-invocation or global
/// 256-event cap. Everything that is still open stays in
/// `MacroInvocation::pending_models` for the next pass.
fn poll_pending_models(
    host: &mut Host,
    runner: &mut crate::macros::MacroRunner,
    id: InvocationId,
    now: u64,
) {
    let Some(index) = host
        .macro_invocations
        .iter()
        .position(|invocation| invocation.invocation == id)
    else {
        return;
    };
    let caller_source = host.macro_invocations[index].caller_source;
    let caller_round = host.macro_invocations[index].caller_round;
    let caller = host.macro_invocations[index].caller_turn.twin();
    let pending = std::mem::take(&mut host.macro_invocations[index].pending_models);
    if pending.is_empty() {
        return;
    }
    let mut keep: Vec<PendingModel> = Vec::new();
    let mut terminal: Vec<(PendingModel, Result<Value, StepError>)> = Vec::new();
    let mut queue: VecDeque<PendingModel> = pending.into();
    while let Some(mut model) = queue.pop_front() {
        if !host
            .macro_invocations
            .iter()
            .any(|invocation| invocation.invocation == id)
        {
            dispose_pending_model(host, &mut model, true);
            continue;
        }
        // An invocation that already has a result never waits for a model
        // stream: stop the transport and give back its lane.
        if runner.outcome(id).is_some() || model.cancel.cancelled() {
            dispose_pending_model(host, &mut model, true);
            continue;
        }
        // A revoke of the caller's instance or of its inference right ends
        // the round-trip promptly, not at the next step boundary.
        let (alive, allowed) = {
            let kernel = host.kernel();
            (
                kernel.permits(caller_source, Rights::default()),
                kernel.permits(caller_source, model.rights | Rights::INFERENCE),
            )
        };
        if !alive || !allowed {
            dispose_pending_model(host, &mut model, true);
            let detail = if !alive {
                "the calling instance is gone"
            } else {
                "the caller no longer holds the rights this step needs"
            };
            terminal.push((
                model,
                Err(StepError::Rejected {
                    detail: detail.to_owned(),
                }),
            ));
            continue;
        }
        // A model step accepted while live may wait for shared model quota.
        // If inherited frame evidence expires or its generation moves before
        // the transport is actually started, refuse it here without sending a
        // request. A stream already started before the move is an in-flight
        // receipt: drain it, but later Macro steps still face the same gates.
        if model.stream.is_none()
            && caller.has_frame_evidence()
            && !host.turn_frame_evidence_live(&caller, now)
        {
            dispose_pending_model(host, &mut model, true);
            terminal.push((
                model,
                Err(StepError::Rejected {
                    detail: "stale_frame_evidence: the inherited frame evidence expired before the Macro model step started".to_owned(),
                }),
            ));
            continue;
        }
        if model.stream.is_none()
            && !admit_pending_model(host, &mut model, now, caller_source, caller_round)
        {
            keep.push(model);
            continue;
        }
        // The deadline is absolute: it was fixed when the step was accepted
        // and no delta or empty delta can move it.
        if now >= model.deadline_us {
            dispose_pending_model(host, &mut model, true);
            terminal.push((
                model,
                Err(StepError::Uncertain {
                    detail: "the model step exceeded its wall-time budget".to_owned(),
                }),
            ));
            continue;
        }
        let mut result: Option<Result<Value, StepError>> = None;
        if let Some(stream) = &model.stream {
            // Per-stream allowance, not an invocation-wide cap: this loop runs
            // once for each pending stream in this pass, so the invocation's
            // bound is pending stream count * MODEL_EVENTS_PER_PASS.
            let mut drained = 0usize;
            while drained < MODEL_EVENTS_PER_PASS {
                let event = stream.receiver.try_recv();
                let event = match event {
                    Ok(event) => {
                        stream.backlog.fetch_sub(1, Ordering::SeqCst);
                        stream.queued_bytes.fetch_sub(event_payload_size(&event), Ordering::SeqCst);
                        event
                    },
                    // The sender could enqueue its terminal event and close
                    // just after Empty. Only Disconnected proves the queue
                    // is empty and no more events can arrive.
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let detail = if stream.overflowed.load(Ordering::SeqCst) {
                            "the model transport event queue overflowed its bounded upstream capacity; the step response is incomplete"
                        } else {
                            "the model step stream closed without a terminal event"
                        };
                        result = Some(Err(StepError::Failed { detail: detail.to_owned() }));
                        break;
                    }
                };
                // Enforce the single-event cap before retaining/copying any
                // payload. An oversize event is a typed step failure, never
                // truncated into text and never terminal success. Dropping
                // the receiver/cancelling the token below abandons later events.
                let Some(payload_bytes) = event_payload_bytes(&event, MODEL_EVENT_MAX_BYTES) else {
                    model.text.clear();
                    result = Some(Err(StepError::Failed {
                        detail: format!("the model step response exceeded the per-event payload byte limit ({MODEL_EVENT_MAX_BYTES} bytes)"),
                    }));
                    break;
                };
                // Bound the cumulative payload across this one child model call.
                // Count ignored tool/reasoning/item/other payloads too, so they
                // cannot bypass the memory bound; terminal usage/error text is
                // checked by the per-event cap above and not accumulated as text.
                if !event.is_terminal() {
                    let cumulative = model.payload_bytes.saturating_add(payload_bytes);
                    if cumulative > MODEL_CALL_PAYLOAD_MAX_BYTES {
                        model.text.clear();
                        result = Some(Err(StepError::Failed {
                            detail: format!("the model step response exceeded the cumulative payload byte limit ({MODEL_CALL_PAYLOAD_MAX_BYTES} bytes)"),
                        }));
                        break;
                    }
                    // Charge this accepted event to the macro pool and the Host
                    // total in one ledger step (same single-threaded poll turn
                    // as the per-call accounting, no await). The pool is checked
                    // first, so the legacy macro-budget detail wins; a tighter
                    // Host total refuses with scope host_total. On refusal this
                    // call fails and dispose releases only its own existing
                    // reservation; other pending calls keep theirs and continue.
                    if let Err(refusal) = host.payload_budget.try_charge(PayloadPool::Macro, payload_bytes) {
                        model.text.clear();
                        if let Some(invocation) = host
                            .macro_invocations
                            .iter_mut()
                            .find(|invocation| invocation.invocation == id)
                        {
                            invocation.payload_budget_refusal.get_or_insert(refusal);
                        }
                        result = Some(Err(StepError::Failed {
                            detail: format!("the model step response exceeded the host-wide macro model payload budget ({MODEL_GLOBAL_PAYLOAD_MAX_BYTES} bytes)"),
                        }));
                        break;
                    }
                    model.payload_bytes = cumulative;
                    model.reserved_bytes = cumulative;
                }
                match event {
                    TransportEvent::TextDelta(delta) => {
                        model.text.push_str(&delta);
                        drained += 1;
                    }
                    TransportEvent::ReasoningDelta(_) => {
                        drained += 1;
                    }
                    TransportEvent::Completed { usage } => {
                        model.usage = usage;
                        result = Some(Ok(Value::String(std::mem::take(&mut model.text))));
                        break;
                    }
                    TransportEvent::Failed { error } => {
                        result = Some(Err(StepError::Failed {
                            detail: format!("the model step failed: {error}"),
                        }));
                        break;
                    }
                    TransportEvent::Cancelled => {
                        result = Some(Err(StepError::Uncertain {
                            detail: "the model step was cancelled".to_owned(),
                        }));
                        break;
                    }
                    TransportEvent::ItemAdded(_)
                    | TransportEvent::ItemDone(_)
                    | TransportEvent::FunctionArgsDelta { .. }
                    | TransportEvent::FunctionArgsDone { .. }
                    | TransportEvent::Other { .. } => {
                        drained += 1;
                    }
                }
            }
        }
        match result {
            Some(result) => {
                let cancel_stream = result.is_err();
                dispose_pending_model(host, &mut model, cancel_stream);
                terminal.push((model, result));
            }
            None => keep.push(model),
        }
    }
    // Put back what is still pending before settling anything: a successor
    // started by `settle` may queue another pending model, which must append
    // behind `keep` rather than be overwritten by this pass.
    if let Some(invocation) = host
        .macro_invocations
        .iter_mut()
        .find(|invocation| invocation.invocation == id)
    {
        invocation.pending_models = keep;
    } else {
        for (mut model, _) in terminal {
            dispose_pending_model(host, &mut model, true);
        }
        return;
    }
    for (model, result) in terminal {
        let usage = model.usage.clone();
        let authority = snapshot_authority(host.kernel(), caller_source);
        let def = match host
            .macro_invocations
            .iter()
            .find(|invocation| invocation.invocation == id)
        {
            Some(invocation) => invocation.def.clone(),
            None => continue,
        };
        let mut step_host = MacroStepHost {
            host,
            invocation: id,
            caller: caller.twin(),
            caller_round,
            caller_source,
            def,
            now,
        };
        let progress = runner.settle(&authority, &mut step_host, id, model.ticket, result, now);
        if let Some(usage) = usage
            && let Some(invocation) = step_host
                .host
                .macro_invocations
                .iter_mut()
                .find(|invocation| invocation.invocation == id)
            && let Some(trace) = invocation
                .step_trace
                .iter_mut()
                .find(|trace| trace.id == model.step)
        {
            trace.usage = Some(usage);
        }
        if let Ok(progress) = progress {
            emit_progress(step_host.host, runner, id, &progress, now);
        }
    }
}

/// A failed or cancelled invocation may still have calls waiting for a
/// kernel lane, or acts accepted but not started at the device. A cancel
/// request is idempotent per ticket and never replaces a device receipt.
fn withdraw_effects(host: &mut Host, index: usize, now: u64) {
    for i in 0..host.macro_invocations[index].effects.len() {
        let stream = host.macro_invocations[index].effects[i].stream;
        if host.bridge().has_pending_kernel_stream(stream) {
            host.bridge_mut().cancel_pending_for(stream);
        } else {
            let _ = host.kernel_mut().abort_stream(stream, now);
        }
    }
}

pub(super) fn has_pending_effects(host: &Host) -> bool {
    host.macro_invocations.iter().any(|inv| !inv.effects.is_empty())
}

/// Advance every macro invocation, settle its effects, model streams and
/// calls, then deliver finished outcomes to their calling model rounds.
pub fn pump(host: &mut Host, now: u64) {
    refresh_all(host, now);
    if host.macro_invocations.is_empty() {
        return;
    }
    let mut runner = std::mem::take(&mut host.macro_runner);
    // Withdrawing a high-risk approval also stops invocations already in
    // flight; effects the kernel already dispatched settle once and are never
    // replayed. New invocations are refused by the registry.
    let revoked: Vec<InvocationId> = host
        .macro_invocations
        .iter()
        .filter(|inv| {
            approval_revoked(&runner, inv) && runner.outcome(inv.invocation).is_none()
        })
        .map(|inv| inv.invocation)
        .collect();
    for id in revoked {
        let _ = runner.cancel(id, CancelReason::ApprovalRevoked, now);
    }
    let ids: Vec<InvocationId> = host
        .macro_invocations
        .iter()
        .map(|inv| inv.invocation)
        .collect();
    for id in ids {
        let Some(index) = host
            .macro_invocations
            .iter()
            .position(|inv| inv.invocation == id)
        else {
            continue;
        };
        let caller_source = host.macro_invocations[index].caller_source;
        let caller_round = host.macro_invocations[index].caller_round;
        let caller = host.macro_invocations[index].caller_turn.twin();
        let def = host.macro_invocations[index].def.clone();
        let authority = snapshot_authority(host.kernel(), caller_source);
        let mut step_host = MacroStepHost {
            host,
            invocation: id,
            caller: caller.twin(),
            caller_round,
            caller_source,
            def,
            now,
        };
        if let Ok(progress) = runner.advance(&authority, &mut step_host, id, now) {
            emit_progress(step_host.host, &runner, id, &progress, now);
        }
        // Drain any pending macro model stream without waiting; a completed
        // step settles here and starts its successors in the same pass.
        poll_pending_models(host, &mut runner, id, now);
        // A terminal runner step can still own an unstarted host effect.
        let withdrawing = matches!(
            runner.outcome(id),
            Some(Outcome::Cancelled(_) | Outcome::Failed(_))
        );
        if withdrawing {
            withdraw_effects(host, index, now);
        }
        // Poll effects.
        let mut effects = std::mem::take(&mut host.macro_invocations[index].effects);
        let mut keep_effects = Vec::new();
        let mut terminal_effects = Vec::new();
        for pending in effects.drain(..) {
            match host.kernel_mut().collect_local(pending.stream) {
                Ok(status) => {
                    let terminal = host.bridge().macro_effect_terminal(pending.stream).cloned();
                    let took_uncertain = host.bridge_mut().take_local_uncertain(pending.stream);
                    if took_uncertain {
                        host.macro_invocations[index].uncertain = true;
                    }
                    let effect_uncertain =
                        took_uncertain || matches!(terminal, Some(MacroEffectTerminal::Uncertain(_)));
                    let had_terminal = terminal.is_some();
                    let op = pending.op.clone();
                    let result = if status == Status::Success {
                        Ok(json!({"applied": true, "op": op}))
                    } else {
                        match terminal {
                            Some(MacroEffectTerminal::Uncertain(detail)) => {
                                Err(StepError::Uncertain { detail })
                            }
                            Some(MacroEffectTerminal::Rejected(detail)) if !detail.is_empty() => {
                                Err(StepError::Rejected { detail })
                            }
                            _ => Err(StepError::Rejected {
                                detail: format!("the device ended the effect as {status:?}"),
                            }),
                        }
                    };
                    // The bridge is authoritative for device terminals. A
                    // rejection decided earlier by the kernel/bridge guard (or
                    // a collection failure) has no device terminal yet: record
                    // one authoritative class for this invocation's totals, but
                    // never replace an existing bridge/device terminal.
                    if !had_terminal {
                        // The kernel can expire a queued effect before the bridge
                        // ever sees it (for example a Macro's inherited scene
                        // generation moved while its hid lane was busy). Avoid
                        // marking such a stream dispatched. The invocation still
                        // owns one accepted effect and its terminal observation:
                        // emit the same attribution-bearing rejection a bridge
                        // refusal would report, exactly once, before the Macro
                        // runner consumes the collected status.
                        if status != Status::Success
                            && let Some(origin) = host.bridge().macro_effect_origin(pending.stream)
                        {
                            let reason = match status {
                                Status::Cancelled => "cancelled before dispatch".to_owned(),
                                Status::Denied => "denied before dispatch".to_owned(),
                                Status::Stale => "stale before dispatch".to_owned(),
                                Status::ConditionFailed => "final guard did not hold".to_owned(),
                                Status::Skipped => "skipped before dispatch".to_owned(),
                                _ => format!("the effect ended before dispatch as {status:?}"),
                            };
                            let mut data = json!({
                                "effect_id": origin.effect_id,
                                "op": pending.op.clone(),
                                "reason": reason,
                            });
                            super::device_bridge::add_macro_fields(&mut data, &origin, pending.stream);
                            host.bus.emit(
                                now,
                                EventKind::EffectRejected,
                                Some(caller_source),
                                None,
                                data,
                            );
                        }
                        let audit_terminal = match &result {
                            Ok(_) => MacroEffectTerminal::Applied,
                            Err(StepError::Rejected { .. }) => MacroEffectTerminal::Rejected(String::new()),
                            // Unknown/collection/unsupported terminal without a
                            // device receipt is uncertain, never a fake reject.
                            Err(_) => MacroEffectTerminal::Uncertain(String::new()),
                        };
                        host.bridge_mut().note_macro_terminal(pending.stream, audit_terminal);
                    }
                    host.settle_tool_stream_with_uncertain(pending.stream, status, effect_uncertain, now);
                    terminal_effects.push((pending, result));
                }
                Err(ToolsError::Busy) => keep_effects.push(pending),
                Err(error) => {
                    let _ = host.bridge_mut().take_local_uncertain(pending.stream);
                    host.settle_tool_stream_with_uncertain(pending.stream, Status::Failed, true, now);
                    // Collection failed without a device terminal: the effect
                    // is unknown for this invocation's audit totals, never a
                    // definite rejection. Existing real terminals are kept.
                    if host.bridge().macro_effect_terminal(pending.stream).is_none() {
                        host.bridge_mut().note_macro_terminal(
                            pending.stream,
                            MacroEffectTerminal::Uncertain(String::new()),
                        );
                    }
                    terminal_effects.push((
                        pending,
                        Err(StepError::Failed {
                            detail: format!("the effect stream could not be collected: {error:?}"),
                        }),
                    ));
                }
            }
        }
        host.macro_invocations[index].effects = keep_effects;
        if !terminal_effects.is_empty() {
            host.macro_invocations[index].device_end_us = Some(now);
        }
        for (pending, result) in terminal_effects {
            let authority = snapshot_authority(host.kernel(), caller_source);
            let def = host.macro_invocations[index].def.clone();
            let mut step_host = MacroStepHost {
                host,
                invocation: id,
                caller: caller.twin(),
                caller_round,
                caller_source,
                def,
                now,
            };
            if let Ok(progress) = runner.settle(&authority, &mut step_host, id, pending.ticket, result, now) {
                emit_progress(step_host.host, &runner, id, &progress, now);
            }
        }
        // Poll program calls.
        let mut calls = std::mem::take(&mut host.macro_invocations[index].calls);
        let mut keep_calls = Vec::new();
        let mut terminal_calls = Vec::new();
        for pending in calls.drain(..) {
            match pending.reply.poll(host.kernel(), &caller) {
                Poll::Returned(value) => terminal_calls.push((pending, Ok(value))),
                Poll::Cancelled => terminal_calls.push((
                    pending,
                    Err(StepError::Uncertain {
                        detail: "the called program was cancelled before it answered".to_owned(),
                    }),
                )),
                Poll::Pending => keep_calls.push(pending),
            }
        }
        host.macro_invocations[index].calls = keep_calls;
        for (pending, result) in terminal_calls {
            let authority = snapshot_authority(host.kernel(), caller_source);
            let def = host.macro_invocations[index].def.clone();
            let mut step_host = MacroStepHost {
                host,
                invocation: id,
                caller: caller.twin(),
                caller_round,
                caller_source,
                def,
                now,
            };
            if let Ok(progress) = runner.settle(&authority, &mut step_host, id, pending.ticket, result, now) {
                emit_progress(step_host.host, &runner, id, &progress, now);
            }
        }
        // A final advance records a timeout or a cancellation that arrived
        // after the last settle.
        if runner.outcome(id).is_none() {
            let authority = snapshot_authority(host.kernel(), caller_source);
            let def = host.macro_invocations[index].def.clone();
            let mut step_host = MacroStepHost {
                host,
                invocation: id,
                caller: caller.twin(),
                caller_round,
                caller_source,
                def,
                now,
            };
            if let Ok(progress) = runner.advance(&authority, &mut step_host, id, now) {
                emit_progress(step_host.host, &runner, id, &progress, now);
            }
        }
        // A decided invocation never waits for or leaks a model stream. This
        // catches a model step started in the same wave as a successful
        // return, a deadline or a cancellation: cancel its transport token,
        // release its admission lane and drop the receiver before finishing.
        if let Some(outcome) = runner.outcome(id)
            && let Some(index) = host
                .macro_invocations
                .iter()
                .position(|invocation| invocation.invocation == id)
        {
            // Settling a sibling can fail the invocation during this pass.
            // Withdraw before the host can dispatch newly unblocked calls.
            if !withdrawing && matches!(outcome, Outcome::Failed(_) | Outcome::Cancelled(_)) {
                withdraw_effects(host, index, now);
            }
            let pending = std::mem::take(&mut host.macro_invocations[index].pending_models);
            for mut model in pending {
                dispose_pending_model(host, &mut model, true);
            }
        }
        // Finish the invocation once it has a result and its effects settled.
        // The runner may decide an outcome (timeout/cancel) while a device
        // effect is still in flight: its step status is then no longer Running,
        // so only the host-side pending list proves the device has drained.
        // Keep the invocation and its bridge attribution until every accepted
        // effect reaches its terminal event; a late receipt must still join the
        // invocation that submitted it, never a sibling or the next call.
        // Model streams are different: a timeout or cancellation stops them
        // above and they never hold the invocation open.
        let host_effects_pending = host
            .macro_invocations
            .get(index)
            .is_some_and(|invocation| !invocation.effects.is_empty());
        let host_models_pending = host
            .macro_invocations
            .get(index)
            .is_some_and(|invocation| !invocation.pending_models.is_empty());
        let settled =
            runner.is_settled(id).unwrap_or(true) && !host_effects_pending && !host_models_pending;
        let outcome = runner.outcome(id).cloned();
        if let Some(outcome) = outcome {
            if !settled {
                continue;
            }
            let report = runner.report(id);
            let index = host
                .macro_invocations
                .iter()
                .position(|inv| inv.invocation == id);
            let Some(mut invocation) = index.map(|i| host.macro_invocations.remove(i)) else {
                continue;
            };
            // A terminal outcome can be settled while a host effect still waits
            // for its device receipt (for example when a grant, approval or RUN
            // revocation cancels the invocation mid-effect). Hand those local
            // streams to the device bridge so it collects them and releases the
            // caller's in-flight slot when the receipt arrives; otherwise the
            // round would end with an orphaned effect and the Trigger could
            // never start another round. The bridge never replays them.
            for pending in invocation.effects.drain(..) {
                host.bridge_mut().track_local(pending.stream);
            }
            let uncertain = invocation.uncertain;
            // Aggregate this invocation's own accepted effects from the bridge
            // authority before the terminal registry is forgotten. Do not scan
            // events/steps/Projection and do not include nested invocations or
            // caller-round direct effects. The snapshot is emitted once below.
            let derived_effect_ledger = host.bridge().macro_effect_ledger(id.get());
            let MacroInvocation {
                caller_round,
                root_round,
                queued,
                id: macro_id,
                version,
                started_us,
                step_trace,
                device_end_us,
                caller_source,
                payload_budget_refusal,
                ..
            } = invocation;
            let direct = queued.is_none();
            if let Some(queued) = &queued
                && let Some(round) = host.llm_rounds.get_mut_by_id(caller_round)
            {
                round.pending_macros.remove(&queued.intent.seq);
                match &outcome {
                    Outcome::Returned(value) => round.tool_result(queued, value.clone()),
                    Outcome::Failed(failure) => {
                        round.refuse(queued, &format!("the macro failed: {failure:?}"));
                    }
                    Outcome::Cancelled(reason) => {
                        round.refuse(queued, &format!("the macro was cancelled: {reason:?}"));
                    }
                }
            }
            let (kind, value) = match &outcome {
                Outcome::Returned(value) => ("returned", Some(value.clone())),
                Outcome::Failed(_) => ("failed", None),
                Outcome::Cancelled(_) => ("cancelled", None),
            };
            let steps_json = report.as_ref().map(|r| {
                r.steps
                    .iter()
                    .enumerate()
                    .map(|(ordinal, s)| {
                        let mut entry = serde_json::Map::new();
                        entry.insert("id".to_owned(), json!(s.id));
                        entry.insert("status".to_owned(), json!(format!("{:?}", s.status)));
                        if let Some(trace) = step_trace.get(ordinal) {
                            if let Some(ticket) = trace.ticket {
                                entry.insert("step_ticket".to_owned(), json!(ticket));
                            }
                            if let Some(stream) = trace.stream {
                                let (kernel, sequence) = stream.parts();
                                entry.insert("stream".to_owned(), json!([kernel, sequence]));
                            }
                            if let Some(usage) = &trace.usage {
                                entry.insert("usage".to_owned(), usage.clone());
                            }
                            if let Some(child) = trace.child_round {
                                entry.insert("child_round".to_owned(), json!(child));
                            }
                            if !trace.child_rounds.is_empty() {
                                entry.insert("child_rounds".to_owned(), json!(trace.child_rounds));
                            }
                        }
                        Value::Object(entry)
                    })
                    .collect::<Vec<_>>()
            });
            let mut result = json!({
                "invocation": id.get(),
                "id": macro_id,
                "version": version,
                "kind": kind,
                "value": value,
                "outcome": format!("{outcome:?}"),
                "derived_effect_ledger": derived_effect_ledger.to_json(),
                "direct": direct,
                "caller_round": caller_round.get(),
                "origin": "macro",
                "root_round": root_round.get(),
                "parent_round": caller_round.get(),
                "started_us": started_us,
                "outcome_us": report.as_ref().and_then(|r| r.finished_us),
                "device_end_us": device_end_us,
                "finished_us": now,
                "drained": settled,
                "counters": report.as_ref().map(|r| json!({
                    "steps": r.counters.steps,
                    "effects": r.counters.effects,
                    "programs": r.counters.programs,
                    "model_rounds": r.counters.model_rounds,
                })),
                "steps": steps_json,
            });
            if uncertain { result["uncertain"] = json!(true); }
            if let Some(refusal) = payload_budget_refusal {
                refusal.attach_to(&mut result);
            }
            host.macro_results.insert(caller_source, result.clone());
            host.bus.emit(
                now,
                EventKind::Other("macro.finished".to_owned()),
                Some(caller_source),
                Some(caller_round.get()),
                result,
            );
            host.bridge_mut().forget_macro_effects(id.get());
            if direct {
                match &outcome {
                    Outcome::Returned(_) => {
                        // Normal completion: renew_mode decides whether the
                        // next scheduled or Grace round runs again.
                        let _ = host.finish_round(caller_round, crate::Decision::Silent, now);
                    }
                    Outcome::Failed(failure) => {
                        let reason = format!("the direct macro failed: {failure:?}");
                        match payload_budget_refusal {
                            Some(refusal) => host.fail_round_with_accepted_payload_refusal(caller_round, &reason, refusal, now),
                            None => host.fail_round(caller_round, &reason, now),
                        }
                    }
                    Outcome::Cancelled(reason) => {
                        host.fail_round(
                            caller_round,
                            &format!("the direct macro was cancelled: {reason:?}"),
                            now,
                        );
                    }
                }
            }
        }
    }
    host.macro_runner = runner;
    host.macro_runner.reap(now);
}

/// StepHost bound to the host for one invocation. Steps are handed over once;
/// every check is repeated immediately before the step leaves the host.
struct MacroStepHost<'a> {
    host: &'a mut Host,
    invocation: InvocationId,
    caller: Turn,
    caller_round: super::round::RoundId,
    caller_source: Handle,
    def: Arc<MacroDef>,
    now: u64,
}

/// Route a child turn a macro step spawned through the normal `begin_round`,
/// marking its parent/root round and macro step before the round anchors are
/// emitted. The program/signal child then joins back to `root_round`,
/// `parent_round`, `invocation`, `step` and `via` in its events.
fn spawn_macro_child(
    host: &mut Host,
    turn: Turn,
    parent_round: RoundId,
    invocation: u64,
    step: &str,
    kind: &'static str,
    now: u64,
) -> RoundId {
    let root_round = host.rounds.get(parent_round).map_or(parent_round, |round| round.root_round);
    host.pending_round_origin = Some(RoundOriginHint {
        root_round,
        parent_round,
        macro_origin: MacroOrigin {
            invocation,
            step: step.to_owned(),
            kind,
        },
    });
    host.dispatch_turn(turn, None, now)
}

impl MacroStepHost<'_> {
    /// Record the runner's step ticket as soon as the runner hands the step
    /// over, before any scope or permission check can refuse it.
    fn record_ticket(&mut self, step: &str, ticket: StepTicket) {
        if let Some(invocation) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
            && let Some(trace) = invocation.step_trace.iter_mut().find(|trace| trace.id == step)
        {
            trace.ticket = Some(ticket.get());
        }
    }

    fn record_effect_stream(&mut self, step: &str, stream: Stream) {
        if let Some(invocation) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
            && let Some(trace) = invocation.step_trace.iter_mut().find(|trace| trace.id == step)
        {
            trace.stream = Some(stream);
        }
    }

    fn record_program_child(&mut self, step: &str, child: RoundId) {
        if let Some(invocation) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
            && let Some(trace) = invocation.step_trace.iter_mut().find(|trace| trace.id == step)
        {
            trace.child_round = Some(child.get());
            if !trace.child_rounds.contains(&child.get()) {
                trace.child_rounds.push(child.get());
            }
        }
    }

    fn record_signal_child(&mut self, step: &str, child: RoundId) {
        if let Some(invocation) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
            && let Some(trace) = invocation.step_trace.iter_mut().find(|trace| trace.id == step)
        {
            if !trace.child_rounds.contains(&child.get()) {
                trace.child_rounds.push(child.get());
            }
        }
    }

    fn ensure_live(&self, rights: Rights) -> Result<(), StepError> {
        let kernel = self.host.kernel();
        if !kernel.permits(self.caller_source, Rights::default()) {
            return Err(StepError::Rejected {
                detail: "the calling instance is gone".to_owned(),
            });
        }
        if !kernel.permits(self.caller_source, rights) {
            return Err(StepError::Rejected {
                detail: "the caller no longer holds the rights this step needs".to_owned(),
            });
        }
        Ok(())
    }

    fn bytes_used(&self) -> u64 {
        self.host
            .macro_invocations
            .iter()
            .find(|inv| inv.invocation == self.invocation)
            .map_or(0, |inv| inv.bytes_used)
    }

    fn charge_bytes(&mut self, bytes: u64) {
        if let Some(inv) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
        {
            inv.bytes_used = inv.bytes_used.saturating_add(bytes);
        }
    }

    /// Enforce the macro data scope intersected with the caller's host ACL
    /// scope before any side-effecting step (effect, program, signal or model).
    /// `services` names what this step would touch; an empty scope.services
    /// list means the macro did not restrict services, a non-empty one is a
    /// whitelist. `outbound` is charged against the invocation's max_bytes.
    fn enforce_scope(
        &mut self,
        kind: &str,
        read_only_allowed: bool,
        services: &[String],
        require_all_services: bool,
        outbound: &Value,
    ) -> Result<(), StepError> {
        let scope = effective_scope(self.host, self.caller_source, &self.def.data_scope);
        if scope.data.read_only && !read_only_allowed {
            return Err(StepError::Rejected {
                detail: format!("data scope is read-only; `{kind}` is not a read"),
            });
        }
        let origin = self.host.scene().url.as_deref().and_then(origin_of);
        if let Some(origin) = &origin {
            if scope
                .data
                .denied_origins
                .iter()
                .any(|denied| denied.eq_ignore_ascii_case(origin))
            {
                return Err(StepError::Rejected {
                    detail: format!("origin {origin} is denied by the macro data scope"),
                });
            }
            if scope.no_origins
                || (!scope.data.origins.is_empty()
                    && !scope
                        .data
                        .origins
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(origin)))
            {
                return Err(StepError::Rejected {
                    detail: format!("origin {origin} is outside the macro data scope"),
                });
            }
        } else if scope.no_origins || !scope.data.origins.is_empty() {
            return Err(StepError::Rejected {
                detail: "no observed origin can satisfy the macro data scope".to_owned(),
            });
        }
        if scope.no_services {
            return Err(StepError::Rejected {
                detail: format!("the macro data scope services cannot authorize `{kind}`"),
            });
        }
        if !scope.data.services.is_empty() {
            let allowed = |service: &String| {
                scope
                    .data
                    .services
                    .iter()
                    .any(|candidate| candidate == service)
            };
            if require_all_services {
                if let Some(denied) = services.iter().find(|service| !allowed(service)) {
                    return Err(StepError::Rejected {
                        detail: format!("service `{denied}` is outside the macro data scope for `{kind}`"),
                    });
                }
                if services.is_empty() {
                    return Err(StepError::Rejected {
                        detail: format!("no service named for `{kind}` fits the macro data scope"),
                    });
                }
            } else if !services.iter().any(allowed) {
                return Err(StepError::Rejected {
                    detail: format!("`{kind}` touches no service allowed by the macro data scope"),
                });
            }
        }
        let bytes = serde_json::to_vec(outbound)
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0);
        if let Some(limit) = scope.data.max_bytes {
            let used = self.bytes_used();
            if used.saturating_add(bytes) > limit {
                return Err(StepError::Rejected {
                    detail: format!(
                        "data scope max_bytes {limit} exceeded by `{kind}` ({used}+{bytes})"
                    ),
                });
            }
        }
        self.charge_bytes(bytes);
        Ok(())
    }
}

#[derive(Clone)]
struct EffectiveScope {
    data: DataScope,
    no_origins: bool,
    no_services: bool,
}

fn intersect_whitelists(a: &[String], b: &[String], ignore_case: bool) -> (Vec<String>, bool) {
    let equal = |x: &String, y: &String| {
        if ignore_case {
            x.eq_ignore_ascii_case(y)
        } else {
            x == y
        }
    };
    if a.is_empty() && b.is_empty() {
        return (Vec::new(), false);
    }
    if a.is_empty() {
        return (b.to_vec(), false);
    }
    if b.is_empty() {
        return (a.to_vec(), false);
    }
    let out: Vec<String> = a
        .iter()
        .filter(|x| b.iter().any(|y| equal(x, y)))
        .cloned()
        .collect();
    let none = out.is_empty();
    (out, none)
}

/// The effective scope of every macro step: the macro declaration intersected
/// with the host ACL scope of the calling Trigger when the host installed one.
fn effective_scope(host: &Host, caller: Handle, declared: &DataScope) -> EffectiveScope {
    let Some(caller_scope) = host.caller_scope(caller) else {
        return EffectiveScope {
            data: declared.clone(),
            no_origins: false,
            no_services: false,
        };
    };
    let mut denied = declared.denied_origins.clone();
    for origin in &caller_scope.denied_origins {
        if !denied
            .iter()
            .any(|known| known.eq_ignore_ascii_case(origin))
        {
            denied.push(origin.clone());
        }
    }
    let (origins, no_origins) = intersect_whitelists(&declared.origins, &caller_scope.origins, true);
    let (services, no_services) = intersect_whitelists(&declared.services, &caller_scope.services, false);
    let max_bytes = match (declared.max_bytes, caller_scope.max_bytes) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    EffectiveScope {
        data: DataScope {
            services,
            origins,
            denied_origins: denied,
            read_only: declared.read_only || caller_scope.read_only,
            max_bytes,
        },
        no_origins,
        no_services,
    }
}

fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split('/').next()?;
    if host.is_empty() {
        return None;
    }
    Some(format!("{}://{}", scheme.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

impl StepHost for MacroStepHost<'_> {
    fn effect(&mut self, request: EffectRequest) -> Result<Submission, StepError> {
        if request.cancellation.cancelled() {
            return Err(StepError::Rejected {
                detail: "the macro invocation was cancelled before the effect".to_owned(),
            });
        }
        // Scene-bound inherited evidence fences a new Macro physical effect
        // just as it fences its program/signal relays. Output-only delivery
        // (speak/display/announce/capture) and explicit key_up/button_up
        // release are cleanup, not fresh authority for a physical action: skip
        // only this new evidence refusal so the existing ticket, rights, scope,
        // time and kernel/receipt checks below settle them as before. Kernel
        // expiry/enqueue and the model effect_intent gate use the same cleanup
        // classes. A caller with no frame evidence keeps its prior path too.
        let cleanup = matches!(
            request.op.as_str(),
            "speak" | "display" | "announce" | "capture" | "key_up" | "button_up"
        );
        if !cleanup
            && self.caller.has_frame_evidence()
            && !self.host.turn_frame_evidence_live(&self.caller, self.now)
        {
            return Err(StepError::Rejected {
                detail: "stale_frame_evidence: the inherited frame evidence is no longer live".to_owned(),
            });
        }
        self.record_ticket(&request.step, request.ticket);
        self.ensure_live(request.rights)?;
        if !self.def.required_rights.covers(&rights_spec(request.rights)) {
            return Err(StepError::Rejected {
                detail: "the step asks for rights outside the macro scope".to_owned(),
            });
        }
        let scope = &self.def.effects;
        if !scope.actions.contains(&request.op) {
            return Err(StepError::Rejected {
                detail: format!("action `{}` is outside the macro effect scope", request.op),
            });
        }
        if let Some(resource) = request
            .resources
            .iter()
            .find(|resource| !scope.resources.contains(resource))
        {
            return Err(StepError::Rejected {
                detail: format!("resource `{resource}` is outside the macro effect scope"),
            });
        }
        if request.high_risk && !scope.allow_high_risk {
            return Err(StepError::Rejected {
                detail: "the macro effect scope does not allow high-risk effects".to_owned(),
            });
        }
        let services = if request.resources.is_empty() {
            vec![request.op.clone()]
        } else {
            request.resources.clone()
        };
        let outbound = json!({
            "op": &request.op,
            "target": request.target.as_ref().map(|target| &target.value),
            "args": &request.args,
            "resources": &request.resources,
        });
        self.enforce_scope(
            &request.op,
            request.op == "capture",
            &services,
            true,
            &outbound,
        )?;
        let action = action_of(&request.op, request.target.as_ref(), &request.args).map_err(|detail| {
            StepError::Rejected { detail }
        })?;
        let has_set_task = request
            .target
            .as_ref()
            .is_some_and(|target| target.value.get("$set_task").is_some());
        let any_spec = any_set_spec(request.target.as_ref());
        if has_set_task && any_spec.is_none() {
            return Err(StepError::Rejected {
                detail: "malformed dynamic `$set.task`/`$set.scope` metadata".to_owned(),
            });
        }
        if any_spec.is_some() && !matches!(action, Action::ClickObject { .. }) {
            return Err(StepError::Rejected {
                detail: format!(
                    "dynamic `$set.task`/`$set.scope` is unsupported for {}; omit task and scope or use click",
                    request.op
                ),
            });
        }
        let stream = if matches!(action, Action::ClickObject { .. })
            && let Some(any_spec) = any_spec
        {
            let region = self
                .host
                .scene()
                .viewport_roi()
                .unwrap_or_else(crate::targets::unrestricted_region);
            let max_age = self.host.candidate_max_age_us();
            let set = self.host.tools_mut().any_set(region, max_age);
            let candidates = self.host.tools().candidate_cell();
            let selector = any_spec.selector.clone();
            let labels = any_spec.labels.clone();
            let check_candidates = candidates.clone();
            let check_selector = selector.clone();
            let check_labels = labels.clone();
            let grant = set.grant_where(self.caller_source, move |candidate, version| {
                snapshot_matches_set(&candidates, &selector, &labels, candidate, version)
            });
            let key = crate::targets::TaskKey {
                scope: any_spec.scope,
                id: super::program::tools::task_hash(&any_spec.task),
            };
            let stream = self
                .host
                .kernel_mut()
                .macro_step_any_effect(
                    &self.caller,
                    action,
                    &grant,
                    key,
                    self.now,
                    Some(self.invocation),
                    move |candidate, version| {
                        snapshot_matches_set(
                            &check_candidates,
                            &check_selector,
                            &check_labels,
                            candidate,
                            version,
                        )
                    },
                )
                .map_err(|error| StepError::Rejected {
                    detail: format!("the kernel refused the dynamic effect: {error:?}"),
                })?;
            self.host.tools_mut().track_any(stream, set, key);
            stream
        } else {
            self.host
                .kernel_mut()
                .macro_step_effect(&self.caller, action, self.now, Some(self.invocation))
                .map_err(|error| StepError::Rejected {
                    detail: format!("the kernel refused the effect: {error:?}"),
                })?
        };
        // The bridge records an uncertain terminal receipt against this exact
        // kernel stream; only this invocation can consume that marker.
        self.host.bridge_mut().watch_local_uncertain(stream);
        self.record_effect_stream(&request.step, stream);
        let (kernel, sequence) = stream.parts();
        let origin = {
            let Some(invocation) = self
                .host
                .macro_invocations
                .iter_mut()
                .find(|inv| inv.invocation == self.invocation)
            else {
                return Err(StepError::Rejected {
                    detail: "the macro invocation disappeared before its effect was recorded".to_owned(),
                });
            };
            // Invocation-local monotonic ordinal: concurrent invocations are
            // isolated by `invocation`/`stream`, while effects that already
            // settled inside this invocation are never handed the same id again.
            let effect_id = invocation.next_effect_id;
            let Some(next_effect_id) = effect_id.checked_add(1) else {
                return Err(StepError::Rejected {
                    detail: "the macro invocation exhausted its effect id space".to_owned(),
                });
            };
            invocation.next_effect_id = next_effect_id;
            let origin = MacroEffectOrigin {
                effect_id,
                invocation: self.invocation.get(),
                root_round: invocation.root_round.get(),
                parent_round: invocation.caller_round.get(),
                step: request.step.clone(),
                step_ticket: request.ticket.get(),
                stream,
            };
            invocation.effects.push(PendingEffect {
                ticket: request.ticket,
                stream,
                op: request.op.clone(),
            });
            origin
        };
        // Register before the same drive's `dispatch_effects` can run, so the
        // bridge enriches dispatched/applied/rejected/uncertain with the same
        // tuple. The queued event is emitted here exactly once.
        // Keep holds with the invoking round across step boundaries. Device
        // policy and the invocation's own effect ledger remain independent.
        self.host.bridge_mut().track_macro_step(origin.clone(), self.caller_round);
        self.host.bus.emit(
            self.now,
            EventKind::EffectQueued,
            Some(self.caller_source),
            None,
            json!({
                "effect_id": origin.effect_id,
                "op": request.op,
                "origin": "macro_step",
                "root_round": origin.root_round,
                "parent_round": origin.parent_round,
                "invocation": origin.invocation,
                "step": origin.step,
                "step_ticket": origin.step_ticket,
                "stream": [kernel, sequence],
            }),
        );
        Ok(Submission::Accepted)
    }

    fn program(&mut self, request: ProgramRequest) -> Result<Submission, StepError> {
        if request.cancellation.cancelled() {
            return Err(StepError::Rejected {
                detail: "the macro invocation was cancelled before the program call".to_owned(),
            });
        }
        // A Macro turn may carry frame evidence inherited from the Program
        // that started it (or from model assembly). Its program step is an
        // outbound relay, not a fresh authority: enforce the inherited absolute
        // deadline and scene generation at the Host boundary before selecting
        // an endpoint or calling the kernel. Validity alone on an evidence-free
        // Macro turn is not frame taint and keeps its prior path.
        if self.caller.has_frame_evidence()
            && !self.host.turn_frame_evidence_live(&self.caller, self.now)
        {
            return Err(StepError::Rejected {
                detail: "stale_frame_evidence: the inherited frame evidence is no longer live".to_owned(),
            });
        }
        self.record_ticket(&request.step, request.ticket);
        self.ensure_live(request.rights | Rights::SIGNAL)?;
        let function = if request.function.is_empty() {
            "run"
        } else {
            request.function.as_str()
        };
        let (id, handle) = self
            .host
            .program_endpoint(&request.program, Some(function))
            .map_err(|detail| StepError::Rejected { detail })?;
        let args = match &request.args {
            Value::Array(items) => items.clone(),
            Value::Object(map) => map
                .get("args")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_else(|| vec![request.args.clone()]),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        let services = vec![request.program.clone(), id.to_string(), function.to_string()];
        let outbound = json!({
            "program": &request.program,
            "id": id,
            "function": function,
            "args": &args,
        });
        self.enforce_scope("program", false, &services, false, &outbound)?;
        let payload = json!({"program": id, "function": function, "args": args});
        let allowed = self.host.kernel().permits(self.caller_source, Rights::SIGNAL);
        if !allowed {
            return Err(StepError::Rejected {
                detail: "the caller no longer holds signal for a program call".to_owned(),
            });
        }
        let model = self.host.model_configured();
        let call = self.host.kernel_for_admission()
            .call_via_host(&self.caller, handle, payload, self.now, model);
        let Some((child, reply)) = call else {
            return Err(StepError::Rejected {
                detail: "the kernel refused the program call".to_owned(),
            });
        };
        let child_round = spawn_macro_child(
            self.host,
            child,
            self.caller_round,
            self.invocation.get(),
            &request.step,
            "program",
            self.now,
        );
        self.record_program_child(&request.step, child_round);
        if let Some(invocation) = self
            .host
            .macro_invocations
            .iter_mut()
            .find(|inv| inv.invocation == self.invocation)
        {
            invocation.calls.push(PendingCall {
                ticket: request.ticket,
                reply,
            });
        }
        Ok(Submission::Accepted)
    }

    fn signal(&mut self, request: SignalRequest) -> Result<Submission, StepError> {
        if request.cancellation.cancelled() {
            return Err(StepError::Rejected {
                detail: "the macro invocation was cancelled before the signal".to_owned(),
            });
        }
        // Same inherited-evidence boundary as the macro program step: directed
        // handle signals and named broadcasts must both be refused before any
        // kernel lookup, admission or child dispatch once the inherited hard
        // deadline or scene generation is stale. No frame evidence means no
        // change, including a validity-only round whose configured age elapsed.
        if self.caller.has_frame_evidence()
            && !self.host.turn_frame_evidence_live(&self.caller, self.now)
        {
            return Err(StepError::Rejected {
                detail: "stale_frame_evidence: the inherited frame evidence is no longer live".to_owned(),
            });
        }
        self.record_ticket(&request.step, request.ticket);
        self.ensure_live(request.rights | Rights::SIGNAL)?;
        let route = request
            .route
            .as_str()
            .ok_or_else(|| StepError::Rejected {
                detail: "a signal route must be a string".to_owned(),
            })?;
        let mut services = vec![route.to_owned()];
        if let Some(service) = request.payload.get("service").and_then(Value::as_str) {
            services.push(service.to_owned());
        }
        let outbound = json!({"route": route, "payload": &request.payload});
        self.enforce_scope("signal", false, &services, false, &outbound)?;
        let model = self.host.model_configured();
        if let Ok(handle) = self.host.harness().resolve(route) {
            let allowed = self.host.kernel().permits(self.caller_source, Rights::SIGNAL)
                && self.host.harness().has(self.caller_source, handle, "signal");
            if !allowed {
                return Err(StepError::Rejected {
                    detail: format!("the caller may not signal `{route}`"),
                });
            }
            let report = match self.host.kernel_for_admission().signal_via_host(
                &self.caller, handle, request.payload, self.now, model,
            ) {
                Ok(report) => report,
                Err(error) => {
                    return Err(StepError::Rejected {
                        detail: format!("the kernel refused the signal: {error:?}"),
                    });
                }
            };
            let detail = macro_signal_failure(&report, route);
            let admitted = report.admitted();
            let incomplete = report.refused() + report.pending() + report.unknown() > 0;
            if admitted == 0 {
                return Err(StepError::Rejected { detail });
            }
            // Admitted turns already hold kernel active/charge state. Always
            // adopt every one of them before reporting a partial rejection; an
            // early Err here would orphan those turns and leak their slot.
            for child in report.turns {
                let child_round = spawn_macro_child(
                    self.host,
                    child,
                    self.caller_round,
                    self.invocation.get(),
                    &request.step,
                    "signal",
                    self.now,
                );
                self.record_signal_child(&request.step, child_round);
            }
            if incomplete {
                return Err(StepError::Rejected { detail });
            }
            return Ok(Submission::Done(json!(true)));
        }
        let allowed = self.host.kernel().permits(self.caller_source, Rights::SIGNAL);
        if !allowed {
            return Err(StepError::Rejected {
                detail: "the caller no longer holds signal".to_owned(),
            });
        }
        let report = match self.host.kernel_for_admission().signal_named_with_report(
            &self.caller,
            route,
            Some(request.payload.clone()),
            self.now,
            |_, _| allowed,
            || model,
        ) {
            Ok(report) => report,
            Err(error) => {
                return Err(StepError::Rejected {
                    detail: format!("the kernel refused the signal: {error:?}"),
                });
            }
        };
        let detail = macro_signal_failure(&report, route);
        let admitted = report.admitted();
        let incomplete = report.refused() + report.pending() + report.unknown() > 0;
        if admitted == 0 {
            // All-refused: no kernel turns were started, so nothing can leak.
            // The rejection carries explicit counts/reasons; never "no
            // subscriber" when attempts are non-empty.
            return Err(StepError::Rejected { detail });
        }
        // Partial: admitted children already hold kernel active/charge state.
        // Adopt/spawn every admitted turn BEFORE returning the truthful partial
        // rejection, so none is orphaned and the host owns their settlement.
        for child in report.turns {
            let child_round = spawn_macro_child(
                self.host,
                child,
                self.caller_round,
                self.invocation.get(),
                &request.step,
                "signal",
                self.now,
            );
            self.record_signal_child(&request.step, child_round);
        }
        if incomplete {
            return Err(StepError::Rejected { detail });
        }
        Ok(Submission::Done(json!(true)))
    }


    fn model(&mut self, request: ModelRequest) -> Result<Submission, StepError> {
        if request.cancellation.cancelled() {
            return Err(StepError::Rejected {
                detail: "the macro invocation was cancelled before the model step".to_owned(),
            });
        }
        // Inference is outbound too. A Macro carrying inherited/own frame
        // evidence cannot start a new external model request after the
        // absolute evidence deadline or an observed generation move. The
        // generated text/tool events are not executed by this step; only text
        // returns to the runner, and all later physical steps remain gated.
        // Validity alone on a frame-evidence-free Macro keeps its prior path.
        if self.caller.has_frame_evidence()
            && !self.host.turn_frame_evidence_live(&self.caller, self.now)
        {
            return Err(StepError::Rejected {
                detail: "stale_frame_evidence: the inherited frame evidence is no longer live".to_owned(),
            });
        }
        self.record_ticket(&request.step, request.ticket);
        self.ensure_live(request.rights | Rights::INFERENCE)?;
        let rounds = self.def.budget.max_model_rounds;
        let wall_us = self
            .def
            .budget
            .max_wall_ms
            .saturating_mul(1_000);
        if rounds == 0 || wall_us == 0 {
            return Err(StepError::Rejected {
                detail: "the macro has no model budget for this step".to_owned(),
            });
        }
        if let Some(tool) = request.tools.iter().find(|tool| tool.as_str() == "tg") {
            return Err(StepError::Rejected {
                detail: format!("tool `{tool}` is not allowed in a macro model step"),
            });
        }
        if self.host.model.is_none() {
            return Err(StepError::ModelUnavailable);
        }
        let config = self
            .host
            .round(self.caller_round)
            .and_then(|round| round.config.clone());
        let (host_model, host_provider, _) = super::assembly::host_model_defaults(self.host.config());
        let model_name = config
            .as_ref()
            .and_then(|c| c.inference.model.clone())
            .or(host_model)
            .unwrap_or_else(|| "deepseek-flash".to_owned());
        let provider = config
            .as_ref()
            .and_then(|c| c.inference.provider.clone())
            .or(host_provider)
            .unwrap_or_default();
        let mut prompt = match &request.prompt {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        for input in &request.inputs {
            prompt.push('\n');
            match input {
                Value::String(text) => prompt.push_str(text),
                other => prompt.push_str(&other.to_string()),
            }
        }
        let input = vec![json!({"role": "user", "content": [{"type": "input_text", "text": prompt}]})];
        let tools = if request.tools.is_empty() {
            None
        } else {
            Some(
                request
                    .tools
                    .iter()
                    .map(|name| json!({"type": "function", "name": name, "description": "macro step tool", "parameters": {"type": "object"}}))
                    .collect::<Vec<_>>(),
            )
        };
        let effort = match request.effort {
            crate::inference::Effort::None => None,
            crate::inference::Effort::Low => Some("low"),
            crate::inference::Effort::Medium => Some("medium"),
            crate::inference::Effort::High => Some("high"),
            crate::inference::Effort::Xhigh => Some("xhigh"),
            crate::inference::Effort::Max => Some("max"),
        };
        let services = vec![
            model_name.clone(),
            provider.clone(),
            "llm".to_owned(),
            "model".to_owned(),
        ];
        let outbound = json!({
            "model": &model_name,
            "provider": &provider,
            "prompt": &prompt,
            "inputs": &request.inputs,
            "tools": &request.tools,
        });
        self.enforce_scope("model", false, &services, false, &outbound)?;
        let http = HttpRequest {
            model: model_name.clone(),
            provider: provider.clone(),
            input,
            tools,
            tool_choice: None,
            instructions: None,
            effort: effort.map(str::to_owned),
            max_output: None,
            stream: true,
        };
        let step_id = request.step.clone();
        let Some(invocation_index) = self
            .host
            .macro_invocations
            .iter()
            .position(|inv| inv.invocation == self.invocation)
        else {
            return Err(StepError::Rejected {
                detail: "the macro invocation disappeared before the model step".to_owned(),
            });
        };
        let root_round = self.host.macro_invocations[invocation_index].root_round;
        let started_us = self.host.macro_invocations[invocation_index].started_us;
        // The absolute deadline is fixed here, once, from the invocation's
        // start and the macro wall budget. Deltas and empty deltas never move
        // it. The runner makes the same decision from the same started_us.
        let deadline_us = started_us.saturating_add(wall_us);
        if self.now >= deadline_us {
            return Err(StepError::Rejected {
                detail: "the macro wall-time budget is spent".to_owned(),
            });
        }
        let event = json!({
            "invocation": self.invocation.get(),
            "step": step_id,
            "origin": "macro",
            "root_round": root_round.get(),
            "parent_round": self.caller_round.get(),
            "step_ticket": request.ticket.get(),
            "model": model_name,
            "provider": provider,
            "effort": request.effort,
            "tools": request.tools,
            "scope": request.data_scope,
            "max_rounds": rounds,
            "wall_us": wall_us,
            "deadline_us": deadline_us,
        });
        let mut pending = PendingModel {
            ticket: request.ticket,
            step: request.step,
            cancel: request.cancellation.clone(),
            rights: request.rights,
            deadline_us,
            lease: None,
            launch: Some(Box::new(ModelLaunch { http, event })),
            stream: None,
            text: String::new(),
            payload_bytes: 0,
            reserved_bytes: 0,
            usage: None,
        };
        // Granular write-ahead: persist the macro model-step descriptor and
        // replace the invocation's coarse record before the transport can
        // receive the request. If the checkpoint cannot be written, no
        // request leaves this Host.
        let model_descriptor = crate::checkpoint::PendingItem {
            kind: "macro_model_step".to_owned(),
            id: format!("macro:model_step:{}:{}:{}", self.invocation.get(), pending.step, pending.ticket.get()),
            round: Some(self.caller_round.get()),
            trigger: Some(super::recovery::hc(self.caller_source)),
            round_root: Some(root_round.get()),
            macro_id: Some(self.host.macro_invocations[invocation_index].id.clone()),
            macro_version: Some(self.host.macro_invocations[invocation_index].version),
            epoch: Some(self.invocation.get()),
        };
        if !self.host.checkpoint_record_dispatch(model_descriptor, self.now) {
            return Err(StepError::Rejected { detail: "the durable pending descriptor for the macro model step could not be written".to_owned() });
        }
        // Start immediately when shared quota admits the request; otherwise
        // the pending state waits for a lane and `pump` retries non-blockingly.
        admit_pending_model(
            self.host,
            &mut pending,
            self.now,
            self.caller_source,
            self.caller_round,
        );
        self.host.macro_invocations[invocation_index]
            .pending_models
            .push(pending);
        Ok(Submission::Accepted)
    }

    fn resolve_target(&mut self, request: TargetRequest) -> Result<Option<ResolvedTarget>, StepError> {
        if request.cancellation.cancelled() {
            return Err(StepError::Rejected {
                detail: "the macro invocation was cancelled before target resolution".to_owned(),
            });
        }
        self.record_ticket(&request.step, request.ticket);
        self.ensure_live(request.rights)?;
        if let Value::Object(map) = &request.query
            && map.len() == 1
            && let Some(inner) = map.get("$set")
        {
            return self.resolve_set_target(inner);
        }
        let target = resolve_query(&request.query).ok_or_else(|| StepError::Failed {
            detail: "the target query did not resolve to a point or object".to_owned(),
        })?;
        Ok(Some(ResolvedTarget { value: target }))
    }
}

struct AnySetSpec {
    task: String,
    scope: u64,
    selector: super::program::tools::Selector,
    labels: Option<Vec<String>>,
}

struct ParsedCandidateSet {
    selector: super::program::tools::Selector,
    selector_json: Value,
    labels: Option<Vec<String>>,
    task: Option<(String, u64)>,
}

fn any_set_spec(target: Option<&ResolvedTarget>) -> Option<AnySetSpec> {
    let value = &target?.value;
    let task = value.get("$set_task")?.as_str()?.to_owned();
    let scope = value.get("$set_scope").and_then(Value::as_u64).unwrap_or(0);
    let selector = super::program::tools::Selector::parse(value.get("$set_selector")).ok()?;
    let labels = match value.get("$set_labels") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>(),
        _ => None,
    };
    Some(AnySetSpec { task, scope, selector, labels })
}

fn snapshot_matches_set(
    candidates: &Arc<std::sync::Mutex<Option<super::program::tools::CandidateSnapshot>>>,
    selector: &super::program::tools::Selector,
    labels: &Option<Vec<String>>,
    candidate: crate::targets::Candidate,
    version: u64,
) -> bool {
    if !super::program::tools::snapshot_accepts(candidates, selector, candidate, version) {
        return false;
    }
    let Some(wanted_labels) = labels.as_ref() else {
        return true;
    };
    let guard = candidates
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(snapshot) = guard.as_ref() else {
        return false;
    };
    snapshot
        .items
        .iter()
        .find(|item| item.object_id == candidate.id.object && item.generation == candidate.id.generation)
        .is_some_and(|item| wanted_labels.iter().any(|label| item.label.contains(label)))
}

fn set_string_field(value: &Value, name: &str) -> Result<String, StepError> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| StepError::Rejected {
            detail: format!("`$set.{name}` must be a non-empty string"),
        })
}

fn set_ids_field(value: &Value) -> Result<Vec<u64>, StepError> {
    let items = value.as_array().ok_or_else(|| StepError::Rejected {
        detail: "`$set.ids` must be an array of positive integers".to_owned(),
    })?;
    if items.is_empty() {
        return Err(StepError::Rejected {
            detail: "`$set.ids` must not be empty".to_owned(),
        });
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item.as_u64().filter(|id| *id > 0).ok_or_else(|| StepError::Rejected {
            detail: "`$set.ids` must hold positive integers".to_owned(),
        })?;
        if out.contains(&id) {
            return Err(StepError::Rejected {
                detail: format!("`$set.ids` repeats object {id}"),
            });
        }
        out.push(id);
    }
    Ok(out)
}

fn merge_opt<T: PartialEq>(slot: &mut Option<T>, next: T, field: &str) -> Result<(), StepError> {
    if let Some(existing) = slot.as_ref()
        && existing != &next
    {
        return Err(StepError::Rejected {
            detail: format!("conflicting `$set.{field}` filters"),
        });
    }
    *slot = Some(next);
    Ok(())
}

fn parse_candidate_set(set_map: &Map<String, Value>) -> Result<ParsedCandidateSet, StepError> {
    if set_map.is_empty() {
        return Err(StepError::Rejected {
            detail: "`$set` query must not be empty".to_owned(),
        });
    }
    let mut kind: Option<String> = None;
    let mut label: Option<String> = None;
    let mut labels: Option<Vec<String>> = None;
    let mut ids: Option<Vec<u64>> = None;
    let mut task: Option<String> = None;
    let mut scope: Option<u64> = None;
    let mut all = false;
    let mut apply_entry = |key: &str, value: &Value| -> Result<(), StepError> {
        match key {
            "kind" => merge_opt(&mut kind, set_string_field(value, "kind")?, "kind"),
            "label" => merge_opt(&mut label, set_string_field(value, "label")?, "label"),
            "ids" => merge_opt(&mut ids, set_ids_field(value)?, "ids"),
            "task" => merge_opt(&mut task, set_string_field(value, "task")?, "task"),
            "scope" => {
                let n = value.as_u64().ok_or_else(|| StepError::Rejected {
                    detail: "`$set.scope` must be an unsigned integer".to_owned(),
                })?;
                merge_opt(&mut scope, n, "scope")
            }
            other => Err(StepError::Rejected {
                detail: format!("unsupported `$set` field `{other}`"),
            }),
        }
    };
    for (key, value) in set_map {
        match key.as_str() {
            "all" => {
                if value.as_bool() != Some(true) {
                    return Err(StepError::Rejected {
                        detail: "`$set.all` must be true".to_owned(),
                    });
                }
                all = true;
            }
            "where" => match value {
                Value::Object(where_map) => {
                    if where_map.is_empty() {
                        return Err(StepError::Rejected {
                            detail: "`$set.where` must not be empty".to_owned(),
                        });
                    }
                    for (wk, wv) in where_map {
                        apply_entry(wk, wv)?;
                    }
                }
                Value::Array(items) => {
                    if items.is_empty() {
                        return Err(StepError::Rejected {
                            detail: "`$set.where` label list must not be empty".to_owned(),
                        });
                    }
                    let mut parsed = Vec::with_capacity(items.len());
                    for item in items {
                        parsed.push(set_string_field(item, "where[]")?);
                    }
                    merge_opt(&mut labels, parsed, "where")?;
                }
                _ => {
                    return Err(StepError::Rejected {
                        detail: "`$set.where` must be a filter object or label array".to_owned(),
                    });
                }
            },
            other => apply_entry(other, value)?,
        }
    }
    if scope.is_some() && task.is_none() {
        return Err(StepError::Rejected {
            detail: "`$set.scope` requires `$set.task`".to_owned(),
        });
    }
    if !all && kind.is_none() && label.is_none() && labels.is_none() && ids.is_none() && task.is_none() {
        return Err(StepError::Rejected {
            detail: "`$set` query must specify a filter or `all: true`".to_owned(),
        });
    }
    let mut selector_map = Map::new();
    if let Some(ref ids_val) = ids {
        selector_map.insert("ids".to_owned(), json!(ids_val));
    }
    if let Some(ref kind_val) = kind {
        selector_map.insert("kind".to_owned(), json!(kind_val));
    }
    if let Some(ref label_val) = label {
        selector_map.insert("label".to_owned(), json!(label_val));
    }
    let selector = super::program::tools::Selector::from_parts(ids, kind, label).map_err(|detail| {
        StepError::Rejected {
            detail: format!("invalid `$set` selector: {detail}"),
        }
    })?;
    let selector_json = if selector_map.is_empty() {
        Value::Null
    } else {
        Value::Object(selector_map)
    };
    let task = task.map(|name| (name, scope.unwrap_or(0)));
    Ok(ParsedCandidateSet { selector, selector_json, labels, task })
}

impl MacroStepHost<'_> {
    fn resolve_set_target(&mut self, inner: &Value) -> Result<Option<ResolvedTarget>, StepError> {
        if !self
            .host
            .kernel()
            .permits(self.caller_source, Rights::VIEW | Rights::HID)
        {
            return Err(StepError::Rejected {
                detail: "dynamic `$set` target resolution requires view and hid rights".to_owned(),
            });
        }
        if self.caller.has_frame_evidence()
            && !self.host.turn_frame_evidence_live(&self.caller, self.now)
        {
            return Err(StepError::Rejected {
                detail: "stale_frame_evidence: the inherited frame evidence is no longer live"
                    .to_owned(),
            });
        }
        let Some(set_map) = inner.as_object() else {
            return Err(StepError::Rejected {
                detail: "`$set` query must be a JSON object".to_owned(),
            });
        };
        if set_map.is_empty() {
            return Err(StepError::Rejected {
                detail: "`$set` query must not be empty".to_owned(),
            });
        }
        if set_map.contains_key("track") {
            return self.resolve_set_track(set_map);
        }
        self.resolve_set_candidates(set_map)
    }

    fn resolve_set_track(
        &mut self,
        set_map: &Map<String, Value>,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        for key in set_map.keys() {
            if !matches!(key.as_str(), "track" | "algorithm" | "version") {
                return Err(StepError::Rejected {
                    detail: format!("unsupported `$set` track field `{key}`"),
                });
            }
        }
        let name = set_string_field(&set_map["track"], "track")?;
        let algorithm_arg = match set_map.get("algorithm") {
            None => None,
            Some(value) => Some(set_string_field(value, "algorithm")?),
        };
        let version_arg = match set_map.get("version") {
            None => None,
            Some(value) => {
                let version = value
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| StepError::Rejected {
                        detail: "`$set.version` must be a positive 32-bit integer".to_owned(),
                    })?;
                if algorithm_arg.is_none() {
                    return Err(StepError::Rejected {
                        detail: "`$set.version` requires `$set.algorithm`".to_owned(),
                    });
                }
                Some(version)
            }
        };
        let resolved = match algorithm_arg.as_deref() {
            Some(algorithm) => self.host.tracking.resolve(algorithm, version_arg).map_err(|error| {
                StepError::Rejected {
                    detail: format!("tracking algorithm `{algorithm}` is not usable: {error}"),
                }
            })?,
            None => self.host.tracking.default_resolved().map_err(|error| StepError::Rejected {
                detail: format!("the default tracking algorithm is not usable: {error}"),
            })?,
        };
        let chosen = resolved.id.clone();
        let track = if let Some(existing) = self.host.tools().track_for_algorithm(&name, &chosen) {
            existing
        } else if chosen == self.host.tracking.default_id {
            match self.host.tools().legacy_track(&name) {
                Some(legacy) => legacy,
                None => match self.host.materialize_track_binding(&name, &chosen, self.now) {
                    Ok((track, _)) => track,
                    Err(_) => return Ok(None),
                },
            }
        } else {
            match self.host.materialize_track_binding(&name, &chosen, self.now) {
                Ok((track, _)) => track,
                Err(_) => return Ok(None),
            }
        };
        if !track.algorithm_is_live() {
            return Err(StepError::Rejected {
                detail: format!(
                    "the selected algorithm {}@{} is no longer live for `{name}`",
                    chosen.name, chosen.version
                ),
            });
        }
        let Some(view) = self.host.tools().view_pool() else {
            return Ok(None);
        };
        let latest = move || {
            let pool = view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pool.latest()
        };
        let Some(bound) = track.bind(self.caller_source, self.now, latest) else {
            return Ok(None);
        };
        let Some(hit) = bound.resolve(self.now) else {
            return Ok(None);
        };
        Ok(Some(ResolvedTarget {
            value: json!({"kind": "point", "x": hit.physical.0, "y": hit.physical.1}),
        }))
    }

    fn resolve_set_candidates(
        &self,
        set_map: &Map<String, Value>,
    ) -> Result<Option<ResolvedTarget>, StepError> {
        let parsed = parse_candidate_set(set_map)?;
        let Some(snapshot) = self.host.tools().candidates() else {
            return Ok(None);
        };
        if let Some(issuer) = snapshot.issuer
            && !self.host.kernel().permits(issuer, snapshot.required)
        {
            return Err(StepError::Rejected {
                detail: "the candidate observation issuer lacks view or hid".to_owned(),
            });
        }
        let max_age = self.host.candidate_max_age_us();
        if snapshot.generation != self.host.scene().generation
            || snapshot.scene.epoch != self.host.scene().epoch
            || snapshot.captured_us > self.now
            || self.now.saturating_sub(snapshot.captured_us) > max_age
        {
            return Ok(None);
        }
        let region = self.host.scene().viewport_roi();
        let any_set = self.host.tools().any_lifecycle_set();
        let task_key = parsed.task.as_ref().map(|(task, scope)| crate::targets::TaskKey {
            scope: *scope,
            id: super::program::tools::task_hash(task),
        });
        let chosen = snapshot.members.iter().find_map(|member| {
            if !member.visible || region.is_some_and(|roi| !roi.contains(member.bounds)) {
                return None;
            }
            if let (Some(set), Some(key)) = (&any_set, task_key)
                && set.is_blocked(key, member.id)
            {
                return None;
            }
            let item = snapshot.items.iter().find(|item| {
                item.object_id == member.id.object && item.generation == member.id.generation
            })?;
            if !parsed.selector.matches(item) {
                return None;
            }
            if let Some(wanted_labels) = parsed.labels.as_ref()
                && !wanted_labels.iter().any(|label| item.label.contains(label))
            {
                return None;
            }
            Some(item.object_id)
        });
        let Some(object_id) = chosen else {
            return Ok(None);
        };
        let mut value = json!({"kind": "object", "id": object_id});
        if let Some((task, scope)) = parsed.task {
            value["$set_task"] = json!(task);
            value["$set_scope"] = json!(scope);
            if !parsed.selector_json.is_null() {
                value["$set_selector"] = parsed.selector_json;
            }
            if let Some(labels) = parsed.labels {
                value["$set_labels"] = json!(labels);
            }
        }
        Ok(Some(ResolvedTarget { value }))
    }
}

fn rights_spec(rights: Rights) -> RightsSpec {
    RightsSpec::new(
        Capability::ALL
            .iter()
            .copied()
            .filter(|cap| rights.contains(cap.rights())),
    )
}

fn resolve_query(query: &Value) -> Option<Value> {
    match query {
        Value::Array(items) if items.len() == 2 => {
            let x = items[0].as_i64()?;
            let y = items[1].as_i64()?;
            Some(json!({"kind": "point", "x": x, "y": y}))
        }
        Value::Object(map) => {
            if map.get("x").is_some() && map.get("y").is_some() {
                let x = map.get("x")?.as_i64()?;
                let y = map.get("y")?.as_i64()?;
                Some(json!({"kind": "point", "x": x, "y": y}))
            } else if let Some(id) = map
                .get("id")
                .or_else(|| map.get("object"))
                .and_then(Value::as_u64)
            {
                Some(json!({"kind": "object", "id": id}))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn int_field(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn text_field(value: &Value) -> Option<String> {
    value
        .get("text")
        .or_else(|| value.get("key"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn point_of(target: Option<&ResolvedTarget>, args: &Value) -> Option<(i32, i32)> {
    if let Some(target) = target {
        if target.value.get("kind").and_then(Value::as_str) == Some("point") {
            let x = target.value.get("x")?.as_i64()?;
            let y = target.value.get("y")?.as_i64()?;
            return Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?));
        }
        let x = target.value.get("x").and_then(Value::as_i64);
        let y = target.value.get("y").and_then(Value::as_i64);
        if let (Some(x), Some(y)) = (x, y) {
            return Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?));
        }
    }
    let x = int_field(args, "x")?;
    let y = int_field(args, "y")?;
    Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?))
}

fn object_of(target: Option<&ResolvedTarget>, args: &Value) -> Option<u64> {
    if let Some(target) = target {
        if let Some(id) = target
            .value
            .get("id")
            .or_else(|| target.value.get("object"))
            .and_then(Value::as_u64)
        {
            return Some(id);
        }
    }
    args.get("id")
        .or_else(|| args.get("object"))
        .and_then(Value::as_u64)
}

fn button_of(text: &str) -> Option<Button> {
    match text.trim().to_ascii_lowercase().as_str() {
        "left" => Some(Button::Left),
        "right" => Some(Button::Right),
        "middle" => Some(Button::Middle),
        "x1" => Some(Button::X1),
        "x2" => Some(Button::X2),
        _ => None,
    }
}

fn key_code_of(text: &str) -> Option<u8> {
    let wanted = text.trim();
    (0u8..=255).find(|code| {
        let known = super::device_bridge::key_name(*code);
        !known.starts_with("code:") && known.eq_ignore_ascii_case(wanted)
    })
}

/// Translate one macro effect step into the kernel's typed action. Targets are
/// the resolved point/object of this round; no old position is reused.
fn action_of(op: &str, target: Option<&ResolvedTarget>, args: &Value) -> Result<Action, String> {
    let point = || point_of(target, args).ok_or_else(|| format!("{op} needs a point target or x/y args"));
    let object = || object_of(target, args).ok_or_else(|| format!("{op} needs an object target or id arg"));
    let text = || {
        if let Some(text) = args.get("text").and_then(Value::as_str) {
            return Ok(text.to_owned());
        }
        if let Some(text) = args.as_str() {
            return Ok(text.to_owned());
        }
        text_field(args).ok_or_else(|| format!("{op} needs text"))
    };
    let restore = args.get("restore").and_then(Value::as_bool).unwrap_or(false);
    match op {
        "click" => {
            if let Some(id) = object_of(target, args) {
                if target.is_some() || args.get("id").is_some() || args.get("object").is_some() {
                    return Ok(Action::ClickObject { object: id });
                }
            }
            let (x, y) = point()?;
            Ok(Action::Click { x, y })
        }
        "dblclick" | "dbl_click" => {
            if let Some(id) = object_of(target, args)
                && (target.is_some() || args.get("id").is_some() || args.get("object").is_some())
            {
                return Ok(Action::DblClickObject { object: id });
            }
            let (x, y) = point()?;
            Ok(Action::DblClick { x, y })
        }
        "move" => {
            let (x, y) = point()?;
            Ok(Action::Move { x, y, restore })
        }
        "hover" => {
            if let Some(id) = object_of(target, args)
                && (target.is_some() || args.get("id").is_some())
            {
                return Ok(Action::HoverObject { object: id });
            }
            let (x, y) = point()?;
            Ok(Action::Hover { x, y })
        }
        "scroll" => {
            let (dx, dy) = if args.get("dx").is_some() || args.get("dy").is_some() {
                let dx = int_field(args, "dx").ok_or_else(|| "scroll needs dx/dy".to_owned())?;
                let dy = int_field(args, "dy").ok_or_else(|| "scroll needs dx/dy".to_owned())?;
                (
                    i32::try_from(dx).map_err(|_| "scroll dx out of range".to_owned())?,
                    i32::try_from(dy).map_err(|_| "scroll dy out of range".to_owned())?,
                )
            } else if let Some(text) = text_field(args).or_else(|| args.as_str().map(str::to_owned)) {
                let (dx, dy) = text
                    .split_once(',')
                    .ok_or_else(|| "scroll text is \"dx,dy\"".to_owned())?;
                (
                    dx.trim().parse::<i32>().map_err(|_| "scroll dx".to_owned())?,
                    dy.trim().parse::<i32>().map_err(|_| "scroll dy".to_owned())?,
                )
            } else {
                return Err("scroll needs dx/dy".to_owned());
            };
            if let Some(id) = object_of(target, args)
                && (target.is_some() || args.get("id").is_some() || args.get("object").is_some())
            {
                return Ok(Action::ScrollObject { object: id, dx, dy });
            }
            if args.get("x").is_some() && args.get("y").is_some() {
                let (x, y) = point()?;
                return Ok(Action::ScrollAt { x, y, dx, dy });
            }
            Ok(Action::Scroll { dx, dy })
        }
        "fill" | "type" | "fill_at" => {
            let text = text()?;
            if op == "fill"
                && (target.is_some() || args.get("id").is_some() || args.get("object").is_some())
            {
                let object = object()?;
                return Ok(Action::FillObject { object, text });
            }
            if op == "fill_at" || args.get("x").is_some() {
                let (x, y) = point()?;
                return Ok(Action::FillAt { x, y, text });
            }
            Ok(Action::Type { text })
        }
        "press" => {
            let text = text()?;
            let code = key_code_of(&text).ok_or_else(|| format!("unknown key name {text}"))?;
            Ok(Action::Press { code })
        }
        "key_down" | "hold_key" => {
            let text = text()?;
            let code = key_code_of(&text).ok_or_else(|| format!("unknown key name {text}"))?;
            Ok(Action::HoldKey { code })
        }
        "key_up" => {
            let text = text()?;
            let code = key_code_of(&text).ok_or_else(|| format!("unknown key name {text}"))?;
            Ok(Action::KeyUp { code })
        }
        "hold_button" | "button_down" => {
            let text = text()?;
            let button = button_of(&text).ok_or_else(|| format!("unknown button name {text}"))?;
            Ok(Action::HoldButton { button })
        }
        "button_up" => {
            let text = text()?;
            let button = button_of(&text).ok_or_else(|| format!("unknown button name {text}"))?;
            Ok(Action::ButtonUp { button })
        }
        "focus" => {
            let window = int_field(args, "window")
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| "focus needs a window".to_owned())?;
            Ok(Action::Focus { window, restore })
        }
        "virtual_click" => {
            let window = int_field(args, "window")
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| "virtual_click needs a window".to_owned())?;
            let (x, y) = point()?;
            Ok(Action::VirtualClick { window, x, y })
        }
        "speak" => Ok(Action::Speak { text: text()? }),
        "display" => Ok(Action::Display { text: text()? }),
        "announce" => Ok(Action::Announce { text: text()? }),
        "capture" => Ok(Action::Capture),
        "drag" => {
            let from = args.get("from").and_then(Value::as_array);
            let to = args.get("to").and_then(Value::as_array);
            let cvt = |n: i64, what: &str| i32::try_from(n).map_err(|_| format!("drag {what} out of range"));
            let (to_x, to_y) = match (int_field(args, "to_x"), int_field(args, "to_y")) {
                (Some(x), Some(y)) => (x, y),
                _ => match to {
                    Some(pair) => (
                        pair.first().and_then(Value::as_i64).ok_or_else(|| "drag to x".to_owned())?,
                        pair.get(1).and_then(Value::as_i64).ok_or_else(|| "drag to y".to_owned())?,
                    ),
                    None => {
                        let (x, y) = point()?;
                        (i64::from(x), i64::from(y))
                    }
                },
            };
            if from.is_none()
                && int_field(args, "from_x").is_none()
                && int_field(args, "from_y").is_none()
                && let Some(object) = object_of(target, args)
                && (target.is_some() || args.get("id").is_some() || args.get("object").is_some())
            {
                return Ok(Action::DragObject {
                    object,
                    to_x: cvt(to_x, "to_x")?,
                    to_y: cvt(to_y, "to_y")?,
                });
            }
            let (from_x, from_y) = match (int_field(args, "from_x"), int_field(args, "from_y")) {
                (Some(x), Some(y)) => (x, y),
                _ => {
                    let from = from.ok_or_else(|| "drag needs a source".to_owned())?;
                    (
                        from.first().and_then(Value::as_i64).ok_or_else(|| "drag from x".to_owned())?,
                        from.get(1).and_then(Value::as_i64).ok_or_else(|| "drag from y".to_owned())?,
                    )
                }
            };
            Ok(Action::Drag {
                from_x: cvt(from_x, "from_x")?,
                from_y: cvt(from_y, "from_y")?,
                to_x: cvt(to_x, "to_x")?,
                to_y: cvt(to_y, "to_y")?,
            })
        }
        other => Err(format!("effect `{other}` cannot be expressed as a kernel action")),
    }
}

/// Macro macro-signal diagnostics use the same counts/reasons as the model
/// tool receipt; an empty attempt list is the only no-subscriber case.
/// All-refused and partial sends are rejected with that structured detail,
/// never with a false "no subscriber" or a bare `true` success.
fn macro_signal_failure(report: &crate::triggers::SignalReport, route: &str) -> String {
    if report.no_subscribers() {
        return format!("no instance subscribes to signal `{route}`");
    }
    format!("signal to `{route}` was not fully delivered: {}", report.receipt(route))
}

#[cfg(test)]
mod signal_receipt_tests {
    use super::macro_signal_failure;
    use crate::{Handle, triggers::{SignalAttempt, SignalReport}};

    fn report(items: Vec<SignalAttempt>) -> SignalReport {
        SignalReport { turns: Vec::new(), attempts: items }
    }

    #[test]
    fn macro_failure_detail_distinguishes_no_subscriber_from_all_refused() {
        let no_sub = report(Vec::new());
        assert!(macro_signal_failure(&no_sub, "orders").contains("no instance subscribes"));
        let all_refused = report(vec![
            SignalAttempt::refused(Handle { kernel: 1, slot: 1, generation: 1 }, "inflight_cap"),
            SignalAttempt::refused(Handle { kernel: 1, slot: 2, generation: 1 }, "unauthorized"),
        ]);
        let detail = macro_signal_failure(&all_refused, "orders");
        assert!(!detail.contains("no instance subscribes"), "all-refused is not no-subscriber: {detail}");
        assert!(detail.contains("\"admitted\":0"), "{detail}");
        assert!(detail.contains("\"refused\":2"), "{detail}");
        assert!(detail.contains("\"partial\":false"), "{detail}");
        assert!(detail.contains("inflight_cap") && detail.contains("unauthorized"), "{detail}");
    }

    #[test]
    fn macro_failure_detail_keeps_partial_admitted_and_refused_visible() {
        let partial = report(vec![
            SignalAttempt::admitted(Handle { kernel: 1, slot: 1, generation: 1 }),
            SignalAttempt::refused(Handle { kernel: 1, slot: 2, generation: 1 }, "inflight_cap"),
        ]);
        // Simulate the receipt counts for an admitted attempt as well: the
        // helper must expose both sides, never a bare success boolean.
        let detail = macro_signal_failure(&partial, "orders");
        assert!(detail.contains("\"partial\":true"), "{detail}");
        assert!(detail.contains("inflight_cap"), "{detail}");
        let receipt = partial.receipt("orders");
        assert_eq!(receipt["admitted"], serde_json::json!(1));
        assert_eq!(receipt["refused"], serde_json::json!(1));
    }
}

