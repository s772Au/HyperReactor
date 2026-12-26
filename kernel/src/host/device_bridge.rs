//! Device bridge: kernel jobs → adapter requests → receipts → `job_done`.
//!
//! The bridge is the only place that talks to a device. It runs on the
//! scheduling thread, never blocks, and does four things for every kernel job:
//!
//! 1. translate the kernel [`Action`] into an adapter request
//!    (`docs/ARCHITECTURE.md` section 7);
//! 2. evaluate the effect with [`security::evaluate`] at the commit point —
//!    `Deny` and `Confirm` never reach the device and the job ends as failed;
//! 3. send the request and remember which kernel ticket it answers;
//! 4. settle the ticket with [`Kernel::job_done`] when the receipt arrives,
//!    which writes the kernel receipt buffer.
//!
//! An `uncertain` receipt is never replayed (ARCHITECTURE I7). Emergency stop
//! cancels the acts that have not started and releases every held input.
//!
//! Effects the adapter protocol cannot express are routed elsewhere rather
//! than dropped: `speak`, `display` and `announce` go to an [`OutputSink`],
//! `capture` becomes a `capture` request, and `button_up` becomes a `release`
//! request.
use crate::{
    Handle, Kernel, Rights,
    adapter::{
        self, ActOp, ActRequest, ActStatus, CaptureRequest, Device, DeviceMessage, DeviceRequest,
        MouseButton, Point, ReleaseRequest, ResponseBody,
    },
    host::{
        config::DeviceConfig,
        round::{EffectLedger, RoundId, RoundKind, RoundTable},
        scene::SceneState,
    },
    input::Button,
    obs::{EventBus, EventKind},
    security::{self, Confirmation, EffectOp, EffectRequest, HitTest, Rule, SecurityContext, Verdict},
    tools::{self, Action, Job, Status, Stream, Submission},
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;

/// Where effects that are not device actions go. The device adapter protocol
/// has no speech or on-screen channel; the host owns those.
pub trait OutputSink: Send + Sync {
    fn speak(&self, text: &str);
    fn display(&self, text: &str);
}

/// Drops every output. The default: a host that has not wired speech or HUD.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullOutput;

impl OutputSink for NullOutput {
    fn speak(&self, _text: &str) {}
    fn display(&self, _text: &str) {}
}

/// Binds a human approval to one exact effect under one rule. Returning
/// `None` leaves the effect unsubmitted.
pub trait ApprovalHook: Send + Sync {
    fn approve(
        &self,
        request: &EffectRequest,
        scene: &security::SceneState,
        rule: Rule,
    ) -> Option<Confirmation>;
}

/// Supplies the hit test the security engine needs for element-bound pointer
/// effects. The adapter protocol has no hit-test message, so a host that wants
/// element-bound effects to pass the default policy provides one here; a host
/// that cannot measure one leaves it unset and the engine denies the effect.
pub trait HitTestHook: Send + Sync {
    fn hit_test(&self, request: &EffectRequest, scene: &security::SceneState) -> Option<HitTest>;
}

/// What the host hands to the bridge on every call.
pub struct BridgeContext<'a> {
    pub scene: &'a SceneState,
    pub rounds: &'a mut RoundTable,
    pub bus: &'a EventBus,
}

/// Everything the host learns from one device message that is not the
/// settlement of a kernel job.
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeEvent {
    Scene(adapter::SceneInfo),
    /// An unsolicited adapter event; the host folds it into the scene.
    Event(adapter::Event),
    /// The device stopped itself.
    Estop { reason: String },
    /// The device stream ended. Every request sent before it is settled.
    Closed { reason: String },
    /// Reply of a capture the bridge issued on behalf of the host (pre-roll).
    Capture {
        ticket: adapter::Ticket,
        reply: adapter::CaptureReply,
    },
    Candidates {
        ticket: adapter::Ticket,
        /// The listing with its scene metadata (epoch/revision/captured/viewport/ROI).
        /// The host decides whether it may replace the published snapshot.
        reply: adapter::CandidateReply,
    },
    /// A host `candidates` request that came back as a protocol failure.
    CandidateFailed {
        ticket: adapter::Ticket,
        failure: adapter::Failure,
    },
    Eval {
        ticket: adapter::Ticket,
        value: serde_json::Value,
    },
    /// A request that produced no result.
    Failed {
        ticket: adapter::Ticket,
        failure: adapter::Failure,
    },
    Log(adapter::Log),
    /// A local program effect reached a terminal state and was collected.
    LocalSettled { stream: Stream, status: Status },
    /// A reply for a request the bridge does not know.
    Unmatched { ticket: adapter::Ticket },
}

/// Counters of one bridge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Jobs the bridge sent to the device.
    pub dispatched: u64,
    pub applied: u64,
    pub rejected: u64,
    pub uncertain: u64,
    /// Effects the security engine refused (deny, or confirm without approval).
    pub denied: u64,
    /// Effects the bridge refused before sending: estop or a closed device.
    pub refused: u64,
    /// Receipts that could not settle their ticket.
    pub unsettled: u64,
    /// Host-issued releases the device did not confirm (an error or a closed
    /// stream before the reply arrived).
    pub release_failed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Act,
    Capture,
    Release,
}

use crate::checkpoint::{DeviceActionId, DeviceOutcome, DeviceRecord};

const RECEIPT_LIMIT: usize = 256;

fn action_id(session: u64, ticket: tools::Ticket) -> DeviceActionId {
    DeviceActionId { session, stream: ticket.stream().parts(), call: ticket.id() }
}

impl Pending {
    fn record(&self, session: u64, outcome: DeviceOutcome, at_us: u64) -> DeviceRecord {
        DeviceRecord {
            id: action_id(session, self.kernel),
            trigger: super::recovery::hc(self.source),
            round: self.attributed_round.or(self.round).map(RoundId::get)
                .or_else(|| self.macro_origin.as_ref().map(|m| m.parent_round)),
            effect_id: self.effect_id,
            invocation: self.macro_origin.as_ref().map(|m| m.invocation),
            ticket: Some(self.device.get()),
            outcome,
            at_us,
        }
    }
}

#[derive(Debug, Clone)]
struct Pending {
    device: adapter::Ticket,
    kernel: tools::Ticket,
    sent_at: u64,
    source: Handle,
    round: Option<RoundId>,
    /// Event/audit attribution only; device ownership/policy keeps `round`.
    attributed_round: Option<RoundId>,
    effect_id: u64,
    op: &'static str,
    kind: PendingKind,
    /// Macro attribution when the pending request was a macro step effect.
    macro_origin: Option<MacroEffectOrigin>,
    /// The key or button this act presses or releases, when it is one of the
    /// hold/release acts the bridge tracks.
    held: Option<Held>,
    /// True for an explicit key/button release: its held entry is only removed
    /// when the device confirms it, never at send time.
    release_held: bool,
    /// Set once this act has been named in a `cancel` request so two cleanup
    /// paths (stream cancel and round release) never withdraw it twice.
    cancelled: bool,

}

/// Attribution of one effect a macro step submitted on its own kernel stream.
/// The stream and the runner's step ticket are the join keys; `effect_id` is
/// the invocation-local ordinal and may repeat across concurrent macros, which
/// is why it is never used alone as a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroEffectOrigin {
    pub effect_id: u64,
    pub invocation: u64,
    pub root_round: u64,
    pub parent_round: u64,
    pub step: String,
    pub step_ticket: u64,
    pub stream: Stream,
}

/// How a tracked macro effect actually ended at the device, preserved apart
/// from the kernel's coarse `Status::Failed` so `Uncertain` stays unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacroEffectTerminal {
    Applied,
    Rejected(String),
    Uncertain(String),
}

#[derive(Clone, Debug)]
struct MacroEffectState {
    origin: MacroEffectOrigin,
    /// True once this macro job reached the bridge commit point. A macro
    /// effect refused by a kernel guard before submission stays false.
    dispatched: bool,
    terminal: Option<MacroEffectTerminal>,
}

/// Write the attribution fields of a macro effect into one event payload.
/// Values are only added when present; direct round effects never call this.
fn add_macro_fields(data: &mut Value, origin: &MacroEffectOrigin, stream: Stream) {
    let (kernel, sequence) = stream.parts();
    let Some(map) = data.as_object_mut() else {
        return;
    };
    map.insert("origin".to_owned(), json!("macro_step"));
    map.insert("root_round".to_owned(), json!(origin.root_round));
    map.insert("parent_round".to_owned(), json!(origin.parent_round));
    map.insert("invocation".to_owned(), json!(origin.invocation));
    map.insert("step".to_owned(), json!(origin.step));
    map.insert("step_ticket".to_owned(), json!(origin.step_ticket));
    map.insert("stream".to_owned(), json!([kernel, sequence]));

}

/// What one receipt settles.
struct Settlement {
    pending: Pending,
    success: bool,
    event: EventKind,
    detail: Option<String>,
}

/// Why an effect was not submitted.
struct Refusal {
    source: Handle,
    stream: Stream,
    round: Option<RoundId>,
    effect_id: u64,
    op: &'static str,
    reason: String,
    rule: Option<Rule>,
    at: u64,
    macro_origin: Option<MacroEffectOrigin>,
}

/// The device bridge of one host.
pub struct DeviceBridge {
    device: Arc<dyn Device>,
    config: DeviceConfig,
    policy: security::Policy,
    approval: Option<Arc<dyn ApprovalHook>>,
    hit_test: Option<Arc<dyn HitTestHook>>,
    output: Arc<dyn OutputSink>,
    pending: Vec<Pending>,
    session: Option<u64>,
    receipts: VecDeque<DeviceRecord>,
    /// Streams of local program effects the bridge collects once they settle.
    local: Vec<Stream>,
    /// Settled local effects a caller has not taken yet.
    settled: Vec<(Stream, Status)>,
    /// Effect streams whose terminal receipt was an uncertain device outcome.
    /// A macro invocation consumes only its own stream's marker to set the
    /// per-invocation `uncertain` flag on the result it reports.
    unknown_local: Vec<Stream>,
    /// Local effect streams a macro step is watching for an uncertain receipt;
    /// only these (and bridge-collected local effects) need an unknown marker.
    watched_local: Vec<Stream>,
    /// Actual terminal event for each local program effect stream, recorded
    /// before kernel.collect_local reports a generic success/failure status.
    local_events: Vec<(Stream, EventKind)>,
    stats: BridgeStats,
    closed: Option<String>,
    estopped: bool,
    scene_request: Option<adapter::Ticket>,
    /// Candidates the device listed, with the scene generation they belong to.
    candidates: Vec<adapter::Candidate>,
    candidates_epoch: Option<u64>,
    /// Tickets of outstanding `candidates` requests made by the host. Kept so
    /// the device pump stays active until the reply (or disconnect) arrives.
    candidate_tickets: Vec<adapter::Ticket>,
    /// Tickets of outstanding host-issued captures (pre-roll or the vision feed).
    capture_tickets: Vec<adapter::Ticket>,
    /// Inputs each round is holding, so that aborting one round releases only
    /// its own keys and buttons.
    held: Vec<(Option<RoundId>, Held)>,
    /// Macro step effects this bridge has been told about before dispatch.
    /// Entries stay until the owning invocation finishes so every lifecycle
    /// event and the final unknown outcome can still be attributed.
    macro_effects: Vec<MacroEffectState>,
    /// Host-issued releases waiting for the device's confirmation.
    releases: Vec<PendingRelease>,
    /// The last scene identity the bridge saw, and the changes before it.
    scene_seen: Option<ScenePoint>,
    /// (host time the change became visible, new scene point), oldest first.
    scene_history: VecDeque<(u64, ScenePoint)>,
    /// Round-less kernel streams: the scene point at their first effect.
    stream_plan: Vec<(Stream, ScenePoint)>,
}

/// One input a round pressed and has not released.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Key(String),
    Button(MouseButton),
}

/// The scene identity the bridge has seen reported by the host, plus the
/// revision within it. Kept only to compare a queued effect with the scene it
/// was planned on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScenePoint {
    epoch: u64,
    revision: u64,
    url: Option<String>,
}

impl ScenePoint {
    fn of(scene: &SceneState) -> Self {
        Self {
            epoch: scene.epoch,
            revision: scene.revision,
            url: scene.url.clone(),
        }
    }
}

/// How many scene changes are remembered for checking effects that were queued
/// before the change. Older entries are dropped; an effect older than all of
/// them is compared with the earliest remaining entry.
const SCENE_HISTORY: usize = 64;

/// A host-issued release (one round's abort, or an emergency stop) waiting for
/// the device's list of what it actually lifted.
#[derive(Debug, Clone)]
struct PendingRelease {
    device: adapter::Ticket,
    round: Option<RoundId>,
    purpose: &'static str,
    keys: Vec<String>,
    buttons: Vec<MouseButton>,
    /// The request meant "everything held", so its requested set is not known.
    all: bool,
}

impl DeviceBridge {
    pub fn new(
        device: Arc<dyn Device>,
        config: DeviceConfig,
        policy: security::Policy,
        output: Arc<dyn OutputSink>,
    ) -> Self {
        Self {
            device,
            config,
            policy,
            approval: None,
            hit_test: None,
            output,
            pending: Vec::new(),
            session: None,
            receipts: VecDeque::new(),
            local: Vec::new(),
            settled: Vec::new(),
            unknown_local: Vec::new(),
            watched_local: Vec::new(),
            local_events: Vec::new(),
            stats: BridgeStats::default(),
            closed: None,
            estopped: false,
            scene_request: None,
            candidates: Vec::new(),
            candidates_epoch: None,
            candidate_tickets: Vec::new(),
            capture_tickets: Vec::new(),
            held: Vec::new(),
            macro_effects: Vec::new(),
            releases: Vec::new(),
            scene_seen: None,
            scene_history: VecDeque::new(),
            stream_plan: Vec::new(),
        }
    }

    pub fn with_approval(mut self, hook: Arc<dyn ApprovalHook>) -> Self {
        self.approval = Some(hook);
        self
    }

    pub fn with_hit_test(mut self, hook: Arc<dyn HitTestHook>) -> Self {
        self.hit_test = Some(hook);
        self
    }

    pub fn device(&self) -> &Arc<dyn Device> {
        &self.device
    }

    pub fn stats(&self) -> BridgeStats {
        self.stats
    }

    pub(super) fn begin_receipts(&mut self, session: u64) {
        self.session = Some(session);
    }

    fn remember(&mut self, record: DeviceRecord) {
        if self.receipts.len() == RECEIPT_LIMIT {
            self.receipts.pop_front();
        }
        self.receipts.push_back(record);
    }

    pub(super) fn recover_receipts(&mut self, records: Vec<DeviceRecord>) -> Result<(), String> {
        let mut ids = std::collections::HashSet::new();
        for mut record in records {
            if record.id.session == 0 || self.session.is_none_or(|next| record.id.session >= next)
                || !ids.insert(record.id)
                || (record.ticket.is_none() != (record.outcome == DeviceOutcome::Possible))
            {
                return Err("invalid or duplicate device receipt identity".into());
            }
            if record.outcome == DeviceOutcome::Pending {
                record.outcome = DeviceOutcome::Uncertain;
            }
            self.remember(record);
        }
        Ok(())
    }

    pub(super) fn records(&self) -> impl Iterator<Item = DeviceRecord> + '_ {
        self.receipts.iter().cloned().chain(self.pending.iter().filter_map(|p| {
            Some(p.record(self.session?, DeviceOutcome::Pending, p.sent_at))
        }))
    }

    pub(super) fn possible_record(
        &self, ticket: tools::Ticket, round: &super::round::RoundState, at_us: u64,
    ) -> DeviceRecord {
        let stream = ticket.stream();
        let origin = self.macro_effects.iter().find(|entry| entry.origin.stream == stream)
            .map(|entry| &entry.origin);
        DeviceRecord {
            id: action_id(self.session.expect("durable host"), ticket),
            trigger: super::recovery::hc(round.source),
            round: Some(round.id.get()),
            effect_id: origin.map(|m| m.effect_id)
                .or_else(|| round.effect_id_for(stream, ticket.id()))
                .or_else(|| round.local_effect_id(stream))
                .unwrap_or(u64::from(ticket.id())),
            invocation: origin.map(|m| m.invocation),
            ticket: None,
            outcome: DeviceOutcome::Possible,
            at_us,
        }
    }

    /// Requests the bridge is waiting for.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
    /// Macro streams do not own the caller's kernel stream. Resolve the
    /// caller for checkpoint attribution only, never for device policy.
    pub(super) fn macro_effect_parent(&self, stream: Stream) -> Option<u64> {
        self.macro_effects.iter()
            .find(|entry| entry.origin.stream == stream)
            .map(|entry| entry.origin.parent_round)
    }

    /// One ordered view of each pending ticket. Owner and attribution are
    /// intentionally separate. Neither local Program nor macro attribution
    /// can change device authorization, cancellation or release ownership.
    pub(super) fn pending_rounds(&self) -> impl Iterator<Item = (Option<RoundId>, Option<RoundId>, Option<u64>)> + '_ {
        self.pending.iter().map(|p| (
            p.round,
            p.attributed_round,
            p.macro_origin.as_ref().map(|origin| origin.parent_round),
        ))
    }

    /// Everything the bridge is waiting for, including the scene request and
    /// the host's own captures. The device pump polls only while this is
    /// greater than zero.
    pub fn outstanding(&self) -> usize {
        self.pending.len()
            + usize::from(self.scene_request.is_some())
            + self.candidate_tickets.len()
            + self.capture_tickets.len()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    pub fn is_estopped(&self) -> bool {
        self.estopped
    }

    pub fn set_policy(&mut self, policy: security::Policy) {
        self.policy = policy;
    }

    /// Install the hit-test hook the security engine needs for element-bound
    /// pointer effects.
    pub fn install_hit_test(&mut self, hook: Arc<dyn HitTestHook>) {
        self.hit_test = Some(hook);
    }

    /// Install the hook that binds a human approval to one exact effect.
    pub fn install_approval(&mut self, hook: Arc<dyn ApprovalHook>) {
        self.approval = Some(hook);
    }

    /// Ask the device for the scene, unless one is already on its way.
    /// Returns `None` when the device is gone or a request is outstanding.
    pub fn request_scene(&mut self, now: u64) -> Option<adapter::Ticket> {
        if self.closed.is_some() || self.scene_request.is_some() {
            return None;
        }
        let ticket = self.device.send(DeviceRequest::Scene, now);
        self.scene_request = Some(ticket);
        Some(ticket)
    }

    /// Ask the device to list candidates. The reply replaces the list the
    /// bridge keeps for element metadata.
    pub fn request_candidates(&mut self, roi: Option<adapter::Rect>, now: u64) -> adapter::Ticket {
        let ticket = self.device.send(DeviceRequest::Candidates { roi }, now);
        self.candidate_tickets.push(ticket);
        ticket
    }

    /// The host abandoned a `candidates` request (timeout, scene change,
    /// revocation or disconnect). Forget its ticket so it no longer counts as
    /// outstanding and cannot keep the device pump awake forever. A late reply
    /// for the forgotten ticket is still rejected by the host's ticket check.
    pub fn forget_candidate_request(&mut self, ticket: adapter::Ticket) {
        self.candidate_tickets.retain(|known| *known != ticket);
    }

    /// The host abandoned a host-issued capture (vision timeout/scene change/
    /// reset). Forget its ticket for the same reason.
    pub fn forget_capture_request(&mut self, ticket: adapter::Ticket) {
        self.capture_tickets.retain(|known| *known != ticket);
    }

    /// Issue a capture on behalf of the host (pre-roll). The reply arrives as
    /// [`BridgeEvent::Capture`].
    pub fn request_capture(&mut self, request: CaptureRequest, now: u64) -> adapter::Ticket {
        let ticket = self.device.send(DeviceRequest::Capture(request), now);
        self.capture_tickets.push(ticket);
        ticket
    }

    /// Track a local program effect so that the bridge collects it as soon as
    /// its single call reaches a terminal state.
    pub fn track_local(&mut self, stream: Stream) {
        if !self.local.contains(&stream) {
            self.local.push(stream);
        }
    }

    /// Remember a macro step's kernel stream before its job is dispatched, so
    /// queued/dispatched/settled events carry the same root, parent, invocation,
    /// step and stream. Re-registering the same stream replaces the entry.
    pub fn track_macro_effect(&mut self, origin: MacroEffectOrigin) {
        let stream = origin.stream;
        self.macro_effects.retain(|entry| entry.origin.stream != stream);
        self.macro_effects.push(MacroEffectState {
            origin,
            dispatched: false,
            terminal: None,
        });
    }

    /// Authoritative per-invocation totals for this macro's own accepted
    /// effects, read before [`Self::forget_macro_effects`]. One entry per
    /// accepted effect: queued counts all entries, dispatched counts bridge
    /// commit points, and each terminal class is counted at most once. A
    /// pending/unknown entry is neither applied nor rejected. This is a fresh
    /// aggregate over live bridge authority, not an event/projection scan.
    pub fn macro_effect_ledger(&self, invocation: u64) -> EffectLedger {
        let mut ledger = EffectLedger::default();
        for entry in self.macro_effects.iter().filter(|entry| entry.origin.invocation == invocation) {
            ledger.queued += 1;
            if entry.dispatched {
                ledger.dispatched += 1;
            }
            match &entry.terminal {
                Some(MacroEffectTerminal::Applied) => ledger.applied += 1,
                Some(MacroEffectTerminal::Rejected(_)) => ledger.rejected += 1,
                Some(MacroEffectTerminal::Uncertain(_)) => ledger.uncertain += 1,
                None => {},
            }
        }
        ledger
    }

    /// Record an authoritative terminal that was decided at host collection
    /// (for example a kernel guard refusal before the bridge commit point).
    /// Never replaces an already recorded device/bridge terminal.
    pub fn note_macro_terminal(&mut self, stream: Stream, terminal: MacroEffectTerminal) {
        if let Some(entry) = self.macro_effects.iter_mut().find(|entry| entry.origin.stream == stream)
            && entry.terminal.is_none()
        {
            entry.terminal = Some(terminal);
        }
    }

    /// Drop every macro effect still attributed to a finished invocation.
    pub fn forget_macro_effects(&mut self, invocation: u64) {
        self.macro_effects
            .retain(|entry| entry.origin.invocation != invocation);
    }

    /// How a macro effect actually ended; `None` while pending or untracked.
    pub fn macro_effect_terminal(&self, stream: Stream) -> Option<&MacroEffectTerminal> {
        self.macro_effects
            .iter()
            .find(|entry| entry.origin.stream == stream)
            .and_then(|entry| entry.terminal.as_ref())
    }

    fn set_macro_terminal(&mut self, stream: Stream, terminal: MacroEffectTerminal) {
        if let Some(entry) = self
            .macro_effects
            .iter_mut()
            .find(|entry| entry.origin.stream == stream)
            && entry.terminal.is_none()
        {
            // First authoritative terminal wins; duplicate/late settlements
            // never increment or reclassify this effect again.
            entry.terminal = Some(terminal);
        }
    }

    /// Whether this local effect stream settled with an uncertain device
    /// outcome, consuming the marker. The bridge records it only from that
    /// stream's own `EffectUncertain` settlement; co-located callers cannot
    /// see each other's markers.
    pub fn take_local_uncertain(&mut self, stream: Stream) -> bool {
        self.watched_local.retain(|known| *known != stream);
        if let Some(index) = self.unknown_local.iter().position(|known| *known == stream) {
            self.unknown_local.remove(index);
            true
        } else {
            false
        }
    }

    /// Start watching one macro-owned local effect stream for an uncertain
    /// device receipt. The marker stays keyed by that exact kernel stream.
    pub fn watch_local_uncertain(&mut self, stream: Stream) {
        if !self.watched_local.contains(&stream) {
            self.watched_local.push(stream);
        }
    }

    /// Whether this kernel local effect stream was already handed to the device
    /// and is waiting for its one receipt. A cancelled macro may leave such a
    /// stream to be collected once, but must abort any stream that is still
    /// queued in the kernel lane (for example waiting for a serialized HID
    /// claim) so it cannot dispatch after revocation.
    pub fn has_pending_kernel_stream(&self, stream: Stream) -> bool {
        self.pending
            .iter()
            .any(|pending| pending.kernel.stream() == stream)
    }

    /// Drop candidates that belong to an older scene generation.
    pub fn invalidate_candidates(&mut self, epoch: u64) {
        if self.candidates_epoch.is_some_and(|known| known != epoch) {
            self.candidates.clear();
            self.candidates_epoch = None;
        }
    }

    /// Candidates the device listed in the current scene generation.
    pub fn candidates(&self) -> &[adapter::Candidate] {
        &self.candidates
    }

    /// Remember scene identity changes so that an effect queued before one is
    /// judged against the scene it was planned on, not against the new scene.
    /// Called at the start of every dispatch pass, which the host runs on every
    /// step even when there is no effect to send.
    fn track_scene(&mut self, scene: &SceneState, now: u64) {
        let point = ScenePoint::of(scene);
        match &self.scene_seen {
            Some(seen) if *seen == point => {}
            Some(_) => {
                // The host observed the change at `observed_us`; a step that
                // reads its clock later than that still saw the change no
                // earlier than now. Taking the later reading keeps a round
                // that began after the host knew the new scene from being
                // mistaken for one that began before it.
                let at = scene.observed_us.max(now);
                self.scene_seen = Some(point.clone());
                self.scene_history.push_back((at, point));
                while self.scene_history.len() > SCENE_HISTORY {
                    self.scene_history.pop_front();
                }
            }
            None => {
                let at = if scene.observed_us > 0 {
                    scene.observed_us
                } else {
                    now
                };
                self.scene_seen = Some(point.clone());
                self.scene_history.push_back((at, point));
            }
        }
    }

    /// Send a release the host decided on (one round's abort or an emergency
    /// stop) and keep its ticket so the adapter's list of what was actually
    /// lifted can be matched with what was asked for.
    fn send_tracked_release(
        &mut self,
        keys: Option<Vec<String>>,
        buttons: Option<Vec<MouseButton>>,
        round: Option<RoundId>,
        purpose: &'static str,
        now: u64,
    ) -> Option<adapter::Ticket> {
        let keys = keys.filter(|keys| !keys.is_empty());
        let buttons = buttons.filter(|buttons| !buttons.is_empty());
        // Both helpers use `None` for "lift everything still held". That is
        // only meaningful for an emergency stop; an ordinary round release
        // with nothing recorded sends nothing.
        let all = keys.is_none() && buttons.is_none();
        if all && purpose != "estop" {
            return None;
        }
        let ticket = self.device.send(
            DeviceRequest::Release(ReleaseRequest {
                keys: keys.clone(),
                buttons: buttons.clone(),
            }),
            now,
        );
        self.releases.push(PendingRelease {
            device: ticket,
            round,
            purpose,
            keys: keys.unwrap_or_default(),
            buttons: buttons.unwrap_or_default(),
            all,
        });
        Some(ticket)
    }

    /// Drain every job the kernel is ready to start. Returns how many jobs
    /// reached a device or an output sink; a job the engine or the bridge
    /// refused is counted by [`DeviceBridge::stats`], not here. Never blocks:
    /// a request is queued, not awaited.
    pub fn dispatch(&mut self, kernel: &mut Kernel, now: u64, ctx: &mut BridgeContext<'_>) -> usize {
        self.dispatch_interruptible(kernel, now, ctx, None)
    }

    pub(super) fn dispatch_interruptible(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        stop: Option<&std::sync::atomic::AtomicBool>,
    ) -> usize {
        self.track_scene(ctx.scene, now);
        let mut sent = 0usize;
        loop {
            let Self {
                device,
                config,
                policy,
                approval,
                hit_test,
                output,
                pending,
                session,
                stats,
                closed,
                estopped,
                candidates,
                held,
                macro_effects,
                local,
                local_events,
                scene_history,
                stream_plan,
                ..
            } = self;
            let state = SubmitState {
                stop,
                device,
                config,
                policy,
                approval: approval.as_ref(),
                hit_test: hit_test.as_ref(),
                output,
                pending,
                session: *session,
                stats,
                sent: &mut sent,
                closed: closed.is_some(),
                estopped: *estopped,
                candidates,
                held,
                scene_history,
                stream_plan,
                scene: ctx.scene,
                rounds: &mut *ctx.rounds,
                bus: ctx.bus,
                macro_effects: &mut *macro_effects,
                local,
                local_events,
            };
            let outcome = kernel.dispatch_next(
                || now,
                |k: &Kernel, job: &Job, at: u64| submit(k, job, at, state),
            );
            match outcome {
                Ok(Some(_)) => {}
                Ok(None) => break,
                // A clock that runs backwards stops this pass; the next step
                // retries with a later reading.
                Err(_) => break,
            }
        }
        self.settle_local(kernel, ctx);
        sent
    }

    /// Take everything the device has to say and settle the kernel tickets.
    pub fn poll(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
    ) -> Vec<BridgeEvent> {
        let messages = self.device.poll();
        self.poll_messages(kernel, now, ctx, messages)
    }

    /// Settle a batch of device messages the host already drained.
    pub fn poll_messages(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        messages: Vec<DeviceMessage>,
    ) -> Vec<BridgeEvent> {
        let mut out = Vec::new();
        for message in messages {
            match message {
                DeviceMessage::Response(response) => {
                    self.settle_response(kernel, now, ctx, response, &mut out);
                }
                DeviceMessage::Event(event) => {
                    let navigation = event.kind == adapter::EventKind::Navigation;
                    out.push(BridgeEvent::Event(event));
                    // A navigation event says the document moved; the host
                    // records the new URL, generation and (non-user) cause. It
                    // is a one-shot warning, not a permanent state: ask the
                    // device for a fresh scene so the host re-baselines and a
                    // later, newly planned effect can be judged on the new
                    // document instead of being denied by the old navigation
                    // flag forever.
                    if navigation && !self.estopped && self.closed.is_none() {
                        self.request_scene(now);
                    }
                }
                DeviceMessage::Estop { reason } => {
                    self.estopped = true;
                    out.push(BridgeEvent::Estop { reason });
                }
                DeviceMessage::Log(log) => out.push(BridgeEvent::Log(log)),
                DeviceMessage::Closed { reason } => {
                    self.closed = Some(reason.clone());
                    self.candidate_tickets.clear();
                    self.capture_tickets.clear();
                    // The device settles every request before it closes. A
                    // request still pending here can only be unknown.
                    self.settle_leftovers(kernel, now, ctx);
                    // A release that was still outstanding can no longer be
                    // confirmed; record it as failed instead of assuming it.
                    for release in std::mem::take(&mut self.releases) {
                        self.stats.release_failed += 1;
                        ctx.bus.emit(
                            now,
                            EventKind::Other("input.release_failed".to_owned()),
                            None,
                            release.round.map(RoundId::get),
                            json!({
                                "ticket": release.device.get(),
                                "purpose": release.purpose,
                                "reason": reason,
                                "keys": release.keys,
                                "buttons": release.buttons.iter().map(|b| mouse_button_name(*b)).collect::<Vec<_>>(),
                                "all": release.all,
                            }),
                        );
                    }
                    out.push(BridgeEvent::Closed { reason });
                }
            }
        }
        for (stream, status) in self.settle_local(kernel, ctx) {
            out.push(BridgeEvent::LocalSettled { stream, status });
        }
        out
    }

    /// Withdraw the acts that have not started. The device answers each with
    /// `rejected` (`cancelled`) or, when it had already started, with its own
    /// receipt.
    pub fn cancel_pending(&mut self) -> usize {
        let tickets: Vec<adapter::Ticket> = self
            .pending
            .iter_mut()
            .filter(|p| p.kind == PendingKind::Act && !p.cancelled)
            .map(|p| {
                p.cancelled = true;
                p.device
            })
            .collect();
        if !tickets.is_empty() {
            self.device.cancel(&tickets);
        }
        tickets.len()
    }

    /// Withdraw the acts of one kernel stream that have not started. Another
    /// round's acts are left alone.
    pub fn cancel_pending_for(&mut self, stream: Stream) -> usize {
        let tickets: Vec<adapter::Ticket> = self
            .pending
            .iter_mut()
            .filter(|p| p.kind == PendingKind::Act && !p.cancelled && p.kernel.stream() == stream)
            .map(|p| {
                p.cancelled = true;
                p.device
            })
            .collect();
        if !tickets.is_empty() {
            self.device.cancel(&tickets);
        }
        tickets.len()
    }

    /// Withdraw the unstarted acts of one round, whatever stream they were
    /// queued on. A round may have reopened a second stream; an abort must not
    /// leave a hold queued there to press a key after the round's release.
    pub fn cancel_pending_round(&mut self, round: RoundId) -> usize {
        let tickets: Vec<adapter::Ticket> = self
            .pending
            .iter_mut()
            .filter(|p| p.kind == PendingKind::Act && !p.cancelled && p.round == Some(round))
            .map(|p| {
                p.cancelled = true;
                p.device
            })
            .collect();
        if !tickets.is_empty() {
            self.device.cancel(&tickets);
        }
        tickets.len()
    }

    /// Release the keys and buttons one round is holding. Returns how many
    /// releases were sent (0 or 1).
    ///
    /// The round's unstarted acts are cancelled first, so a hold that has not
    /// begun cannot press a key after the release has gone out. The held
    /// entries are cleared here (the round is over); the adapter's own
    /// `released` list is matched against the tracked release and recorded as
    /// `input.released`, or re-queued and reported as `input.release_failed`.
    pub fn release_for(&mut self, round: Option<RoundId>, now: u64) -> usize {
        if let Some(id) = round {
            self.cancel_pending_round(id);
        }
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        self.held.retain(|(owner, input)| {
            if *owner != round {
                return true;
            }
            match input {
                Held::Key(name) => keys.push(name.clone()),
                Held::Button(button) => buttons.push(*button),
            }
            false
        });
        if keys.is_empty() && buttons.is_empty() {
            return 0;
        }
        keys.sort();
        keys.dedup();
        let mut unique = Vec::new();
        for button in buttons {
            if !unique.contains(&button) {
                unique.push(button);
            }
        }
        let sent = self
            .send_tracked_release(
                Some(keys),
                Some(unique),
                round,
                "release",
                now,
            )
            .is_some();
        usize::from(sent)
    }

    /// Emergency stop: the device stops starting actions and releases every
    /// held input; the bridge cancels what has not started and asks for a full
    /// release as well. Already started actions keep their receipts and are
    /// never replayed.
    pub fn estop(&mut self, reason: &str, now: u64) {
        self.estopped = true;
        self.cancel_pending();
        self.held.clear();
        self.device.estop(reason);
        // The adapter also releases on its own estop channel. The explicit
        // full release is kept as a second line for adapters that only latch
        // the stop; its ticket is tracked until the stream closes.
        self.send_tracked_release(None, None, None, "estop", now);
    }

    fn settle_response(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        response: adapter::Response,
        out: &mut Vec<BridgeEvent>,
    ) {
        let ticket = response.ticket;
        if self.scene_request == Some(ticket) {
            self.scene_request = None;
        }
        if let Some(index) = self.releases.iter().position(|release| release.device == ticket) {
            let release = self.releases.remove(index);
            match &response.body {
                ResponseBody::Release(released) => {
                    ctx.bus.emit(
                        now,
                        EventKind::Other("input.released".to_owned()),
                        None,
                        release.round.map(RoundId::get),
                        json!({
                            "ticket": ticket.get(),
                            "purpose": release.purpose,
                            "requested": {
                                "keys": release.keys,
                                "buttons": release.buttons.iter().map(|b| mouse_button_name(*b)).collect::<Vec<_>>(),
                                "all": release.all,
                            },
                            "released": released,
                        }),
                    );
                }
                other => {
                    self.stats.release_failed += 1;
                    let (reason, code) = match other {
                        ResponseBody::Failed(failure) => {
                            (failure.message.clone(), Some(failure.code.clone()))
                        }
                        _ => ("unexpected reply to release".to_owned(), None),
                    };
                    // The device did not confirm the release. Put the
                    // requested inputs back so a later release or an estop
                    // tries again; never count them as lifted.
                    if !release.all {
                        for key in &release.keys {
                            self.held.push((release.round, Held::Key(key.clone())));
                        }
                        for button in &release.buttons {
                            self.held.push((release.round, Held::Button(*button)));
                        }
                    }
                    ctx.bus.emit(
                        now,
                        EventKind::Other("input.release_failed".to_owned()),
                        None,
                        release.round.map(RoundId::get),
                        json!({
                            "ticket": ticket.get(),
                            "purpose": release.purpose,
                            "reason": reason,
                            "code": code,
                            "requested": {
                                "keys": release.keys,
                                "buttons": release.buttons.iter().map(|b| mouse_button_name(*b)).collect::<Vec<_>>(),
                                "all": release.all,
                            },
                        }),
                    );
                }
            }
            return;
        }
        let Some(index) = self.pending.iter().position(|p| p.device == ticket) else {
            match response.body {
                ResponseBody::Scene(info) => out.push(BridgeEvent::Scene(info)),
                ResponseBody::Capture(reply) => {
                    self.capture_tickets.retain(|known| *known != ticket);
                    out.push(BridgeEvent::Capture { ticket, reply });
                }
                ResponseBody::Candidates(reply) => {
                    self.candidate_tickets.retain(|known| *known != ticket);
                    // Keep the old element-metadata cache for ClickObject only
                    // when the reply states the scene currently in ctx.scene.
                    // A reply for a newer/older generation is passed on to the
                    // host (which may publish it after its own checks) but never
                    // cached here under the wrong generation.
                    match reply.scene.as_ref() {
                        Some(meta) if meta.epoch == ctx.scene.epoch => {
                            self.candidates = reply.items.clone();
                            self.candidates_epoch = Some(ctx.scene.epoch);
                        }
                        Some(_) => {
                            if self.candidates_epoch.is_some_and(|epoch| epoch != ctx.scene.epoch) {
                                self.candidates.clear();
                                self.candidates_epoch = None;
                            }
                        }
                        None => {}
                    }
                    out.push(BridgeEvent::Candidates { ticket, reply });
                }
                ResponseBody::Eval(value) => out.push(BridgeEvent::Eval { ticket, value }),
                ResponseBody::Failed(failure) => {
                    self.capture_tickets.retain(|known| *known != ticket);
                    if self.candidate_tickets.contains(&ticket) {
                        self.candidate_tickets.retain(|known| *known != ticket);
                        out.push(BridgeEvent::CandidateFailed { ticket, failure });
                    } else {
                        out.push(BridgeEvent::Failed { ticket, failure });
                    }
                }
                ResponseBody::Release(_) | ResponseBody::Act(_) => {
                    out.push(BridgeEvent::Unmatched { ticket })
                }
            }
            return;
        };
        let pending = self.pending.remove(index);
        let (success, event, detail) = match (&pending.kind, &response.body) {
            (PendingKind::Act, ResponseBody::Act(reply)) => {
                let event = match reply.status {
                    ActStatus::Applied => EventKind::EffectApplied,
                    ActStatus::Rejected => EventKind::EffectRejected,
                    ActStatus::Uncertain => EventKind::EffectUncertain,
                };
                (reply.status == ActStatus::Applied, event, Some(reply.detail.clone()))
            }
            (_, ResponseBody::Capture(_)) => (true, EventKind::EffectApplied, None),
            (_, ResponseBody::Release(_)) => (true, EventKind::EffectApplied, None),
            (_, ResponseBody::Failed(failure)) => (
                false,
                EventKind::EffectRejected,
                Some(failure.message.clone()),
            ),
            // An act always answers with a receipt; anything else in its place
            // leaves the effect unknown and is never replayed.
            (PendingKind::Act, _) => (
                false,
                EventKind::EffectUncertain,
                Some("no readable receipt".to_owned()),
            ),
            (_, _) => (
                false,
                EventKind::EffectRejected,
                Some("unexpected reply".to_owned()),
            ),
        };
        self.settle(
            kernel,
            now,
            ctx,
            Settlement {
                pending,
                success,
                event,
                detail,
            },
        );
    }

    fn settle_leftovers(&mut self, kernel: &mut Kernel, now: u64, ctx: &mut BridgeContext<'_>) {
        self.settle_pending_with(kernel, now, ctx, "device closed before a receipt");
    }

    /// Settle every request still in flight as unknown. Once the caller's stop
    /// deadline has passed, a request with no receipt is neither applied nor
    /// refuted: it is `uncertain`, recorded once, and never replayed. Returns
    /// how many pending requests were settled.
    pub(crate) fn abandon_pending(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        reason: &str,
    ) -> usize {
        self.settle_pending_with(kernel, now, ctx, reason)
    }

    fn settle_pending_with(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        reason: &str,
    ) -> usize {
        let leftovers: Vec<Pending> = std::mem::take(&mut self.pending);
        let count = leftovers.len();
        for pending in leftovers {
            self.settle(
                kernel,
                now,
                ctx,
                Settlement {
                    pending,
                    success: false,
                    event: EventKind::EffectUncertain,
                    detail: Some(reason.to_owned()),
                },
            );
        }
        count
    }

    fn settle(
        &mut self,
        kernel: &mut Kernel,
        now: u64,
        ctx: &mut BridgeContext<'_>,
        settlement: Settlement,
    ) {
        let Settlement {
            pending,
            success,
            event,
            detail,
        } = settlement;
        // The device's receipt decides what the bridge may still believe is
        // held. A hold it rejected never went down; a release it did not apply
        // leaves the input held so a later release can try again.
        if let Some(input) = &pending.held {
            if pending.release_held {
                if event == EventKind::EffectApplied {
                    self.held.retain(|(owner, held)| !(*owner == pending.round && held == input));
                }
            } else if event == EventKind::EffectRejected {
                self.held.retain(|(owner, held)| !(*owner == pending.round && held == input));
            }
        }
        let local_stream = pending.kernel.stream();
        if self.local.contains(&local_stream)
            && matches!(event, EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain)
        {
            self.local_events.push((local_stream, event.clone()));
        }
        if kernel.job_done(pending.kernel, success, now).is_err() {
            self.stats.unsettled += 1;
        }
        match event {
            EventKind::EffectApplied => self.stats.applied += 1,
            EventKind::EffectRejected => self.stats.rejected += 1,
            _ => self.stats.uncertain += 1,
        }
        if event == EventKind::EffectUncertain {
            let stream = pending.kernel.stream();
            if (self.local.contains(&stream) || self.watched_local.contains(&stream))
                && !self.unknown_local.contains(&stream)
            {
                self.unknown_local.push(stream);
            }
        }
        if let Some(state) = pending.round.and_then(|id| ctx.rounds.get_mut(id)) {
            match event {
                EventKind::EffectApplied => state.ledger.applied += 1,
                EventKind::EffectRejected => state.ledger.rejected += 1,
                EventKind::EffectUncertain => state.ledger.uncertain += 1,
                _ => {}
            }
            if state.ledger.drained() && state.phase == crate::host::round::Phase::Draining {
                state.phase = crate::host::round::Phase::Committing;
            }
        }
        // Remember how a macro step's own effect really ended, so its host
        // maps an unknown device outcome to StepError::Uncertain rather than
        // collapsing it into a definite rejection.
        if let Some(origin) = &pending.macro_origin {
            let terminal = match event {
                EventKind::EffectApplied => MacroEffectTerminal::Applied,
                EventKind::EffectRejected => {
                    MacroEffectTerminal::Rejected(detail.clone().unwrap_or_default())
                }
                _ => MacroEffectTerminal::Uncertain(detail.clone().unwrap_or_default()),
            };
            self.set_macro_terminal(origin.stream, terminal);
        }
        // The adapter ticket is the id the device records the request under;
        // it is present exactly when the effect was handed to the device.
        let mut data = json!({
            "effect_id": pending.effect_id,
            "op": pending.op,
            "ticket": pending.device.get(),
        });
        if let Some(session) = self.session {
            let outcome = match event {
                EventKind::EffectApplied => DeviceOutcome::Applied,
                EventKind::EffectRejected => DeviceOutcome::Rejected,
                _ => DeviceOutcome::Uncertain,
            };
            let record = pending.record(session, outcome, now);
            data["action_id"] = json!(record.id);
            self.remember(record);
        }
        if let Some(origin) = &pending.macro_origin {
            add_macro_fields(&mut data, origin, origin.stream);
        }
        if let Some(detail) = detail
            && !detail.is_empty()
        {
            data["reason"] = json!(detail);
        }
        ctx.bus.emit(
            now,
            event,
            Some(pending.source),
            pending.attributed_round.or(pending.round).map(RoundId::get),
            data,
        );
    }

    /// Collect every tracked local effect that reached a terminal state.
    fn settle_local(
        &mut self,
        kernel: &mut Kernel,
        ctx: &mut BridgeContext<'_>,
    ) -> Vec<(Stream, Status)> {
        let mut settled = Vec::new();
        self.local.retain(|stream| match kernel.collect_local(*stream) {
            Ok(status) => {
                settled.push((*stream, status));
                false
            }
            Err(tools::Error::Busy) => true,
            Err(_) => false,
        });
        for (stream, _) in &settled {
            self.unknown_local.retain(|known| known != stream);
            self.watched_local.retain(|known| known != stream);
        }
        for (stream, status) in &settled {
            let terminal = self.local_events.iter().position(|(known, _)| known == stream).map(|index| self.local_events.remove(index).1);
            if let Some(state) = ctx.rounds.effect_round(*stream).and_then(|id| ctx.rounds.get_mut(id))
            {
                match terminal {
                    Some(EventKind::EffectApplied) => state.ledger.applied += 1,
                    Some(EventKind::EffectRejected) => state.ledger.rejected += 1,
                    Some(EventKind::EffectUncertain) => state.ledger.uncertain += 1,
                    Some(_) | None => match status {
                        Status::Success => state.ledger.applied += 1,
                        Status::Cancelled | Status::Denied | Status::Stale => {
                            state.ledger.rejected += 1
                        }
                        _ => state.ledger.uncertain += 1,
                    },
                }
            }
        }
        self.settled.extend(settled.iter().copied());
        settled
    }

    /// Take the settled local effects. A program runner uses this to tell a
    /// program that its effect reached a terminal state.
    pub fn take_settled(&mut self) -> Vec<(Stream, Status)> {
        std::mem::take(&mut self.settled)
    }
}

/// Everything the submit callback needs. One struct keeps the borrows of the
/// bridge fields disjoint and lets the callback be a plain function.
struct SubmitState<'a> {
    stop: Option<&'a std::sync::atomic::AtomicBool>,
    device: &'a Arc<dyn Device>,
    config: &'a DeviceConfig,
    policy: &'a security::Policy,
    approval: Option<&'a Arc<dyn ApprovalHook>>,
    hit_test: Option<&'a Arc<dyn HitTestHook>>,
    output: &'a Arc<dyn OutputSink>,
    pending: &'a mut Vec<Pending>,
    session: Option<u64>,
    stats: &'a mut BridgeStats,
    /// Jobs this pass sent to a device or an output sink.
    sent: &'a mut usize,
    closed: bool,
    estopped: bool,
    candidates: &'a [adapter::Candidate],
    held: &'a mut Vec<(Option<RoundId>, Held)>,
    scene_history: &'a VecDeque<(u64, ScenePoint)>,
    stream_plan: &'a mut Vec<(Stream, ScenePoint)>,
    scene: &'a SceneState,
    rounds: &'a mut RoundTable,
    bus: &'a EventBus,
    macro_effects: &'a mut Vec<MacroEffectState>,
    local: &'a Vec<Stream>,
    local_events: &'a mut Vec<(Stream, EventKind)>,
}

/// The commit point of one job: translate, evaluate, send.
fn submit(k: &Kernel, job: &Job, at: u64, mut state: SubmitState<'_>) -> Submission {
    let stream = job.ticket.stream();
    let round = state.rounds.by_stream(stream);
    let ledger_round = round.or_else(|| state.rounds.effect_round(stream));
    let macro_origin = state
        .macro_effects
        .iter()
        .find(|entry| entry.origin.stream == stream)
        .map(|entry| entry.origin.clone());
    // The id the effect was queued under is the one the kernel call carries
    // on this stream. The bridge never invents a second, dispatch-order id:
    // an effect denied before this point keeps its queued id and does not
    // shift the ids of the effects that do reach the bridge. A macro effect
    // keeps its invocation-local ordinal; the attribution tuple (invocation,
    // step, stream) is what makes it unique across concurrent macros.
    let effect_id = match &macro_origin {
        Some(origin) => origin.effect_id,
        None => ledger_round
            .and_then(|id| state.rounds.get(id))
            .and_then(|r| r.effect_id_for(stream, job.ticket.id()).or_else(|| r.local_effect_id(stream)))
            .unwrap_or(u64::from(job.ticket.id())),
    };
    if let Some(origin) = &macro_origin {
        if let Some(entry) = state.macro_effects.iter_mut().find(|entry| entry.origin.stream == stream) {
            // Count arrival at the bridge commit point once, exactly where a
            // direct round ledger counts dispatched. This is not a physical
            // device-send proof; host output and bridge refusals reach here.
            entry.dispatched = true;
        }
        let _ = origin;
    }
    if let Some(r) = ledger_round.and_then(|id| state.rounds.get_mut(id)) {
        r.ledger.dispatched += 1;
    }
    let ttl_ms = ttl_of(round.and_then(|id| state.rounds.get(id)), at, state.config);
    let mut translated = translate(&job.action, state.scene, state.config, ttl_ms);

    // The effect was planned on the scene that was current when its round
    // started, not on whatever scene happens to be current when the scheduler
    // reaches it. Compare that point with the scene now and, when they differ,
    // stamp the effect (and the adapter request) with the old generation so
    // the security engine (S11–S15) and the adapter's own epoch check both see
    // the staleness instead of judging a stale plan against a fresh scene.
    let current = ScenePoint::of(state.scene);
    let model_round = round
        .and_then(|id| state.rounds.get(id))
        .is_some_and(|r| r.kind == RoundKind::Model);
    let mut planned = match round {
        Some(id) => match state.rounds.get(id) {
            Some(r) => {
                let planned_at = r.fired_us.min(r.started_us);
                let base = state
                    .scene_history
                    .iter()
                    .rev()
                    .find(|(seen_at, _)| *seen_at <= planned_at)
                    .map(|(_, point)| point.clone())
                    .or_else(|| state.scene_history.front().map(|(_, point)| point.clone()))
                    .unwrap_or_else(|| current.clone());
                let identity_moved = base.epoch != current.epoch || base.url != current.url;
                // A model round plans from one assembled input snapshot. A DOM
                // revision that moved after it began makes that snapshot old.
                // Long-lived program rounds may legitimately act on fresh
                // state much later, so only an identity change invalidates
                // their queued effects; they are not tied to one revision.
                let revision_moved = model_round && base.revision != current.revision;
                if identity_moved || revision_moved {
                    base
                } else {
                    current.clone()
                }
            }
            None => current.clone(),
        },
        None => {
            // A round-less kernel stream (tests, direct tool streams): the
            // scene at its first effect is its baseline; a later effect on the
            // same stream after the scene moved is stale.
            if state.stream_plan.len() > 1024 {
                state.stream_plan.clear();
            }
            let stream = job.ticket.stream();
            if let Some((_, point)) = state.stream_plan.iter().find(|(known, _)| *known == stream) {
                point.clone()
            } else {
                state.stream_plan.push((stream, current.clone()));
                current.clone()
            }
        }
    };
    // Pure releases (explicit key_up/button_up) must be able to finish on
    // the current document even after a DOM revision change. They are safety
    // clean-up, not a stale plan: only the same epoch/URL qualifies, while a
    // navigation/identity change still rejects them as stale. Every other
    // action keeps the planned revision and is subject to S12.
    let release_action = matches!(
        &job.action,
        Action::KeyUp { .. } | Action::ButtonUp { .. }
    );
    if release_action && planned.epoch == current.epoch && planned.url == current.url {
        planned = current.clone();
    }
    if planned != current {
        translated.effect.epoch = planned.epoch;
        translated.effect.revision = planned.revision;
        translated.effect.scene_url = planned.url.clone();
        if let Some(DeviceRequest::Act(act)) = translated.request.as_mut() {
            act.epoch = planned.epoch;
        }
    }
    if let Some(DeviceRequest::Act(act)) = translated.request.as_mut() {
        // Always carry the revision the effect is judged on; optional on the
        // wire for older clients, mandatory from this host.
        act.revision = Some(planned.revision);
    }

    let stopped = |latch: Option<&std::sync::atomic::AtomicBool>| {
        latch.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    };
    if state.estopped || state.closed || stopped(state.stop) {
        state.stats.refused += 1;
        let reason = if state.closed && !state.estopped { "device closed" } else { "estop" };
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason: reason.to_owned(),
                rule: None,
                at,
                macro_origin: macro_origin.clone(),
            },
        );
    }
    // A request the adapter protocol cannot express is never sent half-formed.
    if let Some(reason) = translated.refused.clone() {
        state.stats.refused += 1;
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason,
                rule: None,
                at,
                macro_origin: macro_origin.clone(),
            },
        );
    }
    // An observation the host may no longer plan against.
    if state.config.scene_max_age_us > 0
        && !state.scene.fresh(at, state.config.scene_max_age_us)
    {
        state.stats.refused += 1;
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason: "the scene observation is too old".to_owned(),
                rule: None,
                at,
                macro_origin: macro_origin.clone(),
            },
        );
    }
    // A saturated bridge refuses rather than queue without a bound.
    if state.pending.len() >= state.config.max_pending {
        state.stats.refused += 1;
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason: "the device bridge is saturated".to_owned(),
                rule: None,
                at,
                macro_origin: macro_origin.clone(),
            },
        );
    }

    // The security engine runs immediately before the effect is submitted and
    // its result is never cached (ARCHITECTURE I6).
    let scene = state.scene.security();
    let context = SecurityContext::new(rights_of(k, job.source));
    let mut request = translated.effect.clone();
    // Element metadata comes from the candidates the device listed in this
    // scene generation; an object the device no longer lists has none.
    if let Some(object) = request.object_id {
        request.target = state
            .candidates
            .iter()
            .find(|candidate| candidate.object_id == object)
            .map(element_of);
    }
    request.hit = state
        .hit_test
        .and_then(|hook| hook.hit_test(&request, &scene));
    let mut verdict = security::evaluate(&request, &scene, &context, state.policy);
    if let Verdict::Confirm { rule, .. } = &verdict
        && !stopped(state.stop)
        && let Some(hook) = state.approval
        && let Some(confirmation) = hook.approve(&request, &scene, *rule)
    {
        verdict = security::evaluate(
            &request,
            &scene,
            &context.clone().confirming(confirmation),
            state.policy,
        );
    }
    if let Verdict::Deny { reason, rule } | Verdict::Confirm { reason, rule } = verdict {
        state.stats.denied += 1;
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason,
                rule: Some(rule),
                at,
                macro_origin: macro_origin.clone(),
            },
        );
    }

    // The hit test or approval callback may have blocked. Do not treat
    // the earlier check as permission to send after a trusted Stop.
    if stopped(state.stop) {
        state.stats.refused += 1;
        return refuse(
            &mut state,
            Refusal {
                source: job.source,
                stream,
                round: ledger_round,
                effect_id,
                op: translated.op,
                reason: "estop".to_owned(),
                rule: None,
                at,
                macro_origin,
            },
        );
    }

    match translated.request {
        None => {
            // A host-side output: nothing is outstanding on the device.
            match &job.action {
                Action::Speak { text } => state.output.speak(text),
                Action::Display { text } => state.output.display(text),
                Action::Announce { text } => {
                    state.output.speak(text);
                    state.output.display(text);
                }
                _ => {}
            }
            state.stats.applied += 1;
            *state.sent += 1;
            if let Some(r) = round.and_then(|id| state.rounds.get_mut(id)) {
                r.ledger.applied += 1;
            }
            if state.local.contains(&stream) {
                state.local_events.push((stream, EventKind::EffectApplied));
            }
            let mut data = json!({"effect_id": effect_id, "op": translated.op});
            if let Some(origin) = &macro_origin {
                add_macro_fields(&mut data, origin, stream);
                if let Some(entry) = state.macro_effects.iter_mut().find(|entry| entry.origin.stream == stream) && entry.terminal.is_none() {
                    entry.terminal = Some(MacroEffectTerminal::Applied);
                }
            }
            state.bus.emit(
                at,
                EventKind::EffectApplied,
                Some(job.source),
                ledger_round.map(RoundId::get),
                data,
            );
            Submission::Complete
        }
        Some(request) => {
            let kind = match request {
                DeviceRequest::Act(_) => PendingKind::Act,
                DeviceRequest::Capture(_) => PendingKind::Capture,
                _ => PendingKind::Release,
            };
            // The input this act presses, or releases, is recorded on the
            // pending entry. A hold becomes "held" only provisionally: if the
            // device rejects it, settlement drops it again. A release keeps
            // its held entry until the device confirms it was applied.
            let (held, release_held) = match &job.action {
                Action::HoldKey { code } => (Some(Held::Key(key_name(*code))), false),
                Action::HoldButton { button } => {
                    (Some(Held::Button(mouse_button(*button))), false)
                }
                Action::KeyUp { code } => (Some(Held::Key(key_name(*code))), true),
                Action::ButtonUp { button } => {
                    (Some(Held::Button(mouse_button(*button))), true)
                }
                _ => (None, false),
            };
            let ticket = state.device.send(request, at);
            state.pending.push(Pending {
                device: ticket,
                kernel: job.ticket,
                sent_at: at,
                source: job.source,
                round,
                attributed_round: ledger_round,
                effect_id,
                op: translated.op,
                kind,
                macro_origin: macro_origin.clone(),
                held: held.clone(),
                release_held,
                cancelled: false,
            });
            if let Some(input) = &held
                && !release_held
            {
                state.held.push((round, input.clone()));
            }
            state.stats.dispatched += 1;
            *state.sent += 1;
            let mut data = json!({"effect_id": effect_id, "op": translated.op, "ticket": ticket.get()});
            if let Some(session) = state.session {
                data["action_id"] = json!(action_id(session, job.ticket));
            }
            if let Some(origin) = &macro_origin {
                add_macro_fields(&mut data, origin, stream);
            }
            state.bus.emit(
                at,
                EventKind::EffectDispatched,
                Some(job.source),
                ledger_round.map(RoundId::get),
                data,
            );
            Submission::InFlight
        }
    }
}

/// End a job without sending anything: the effect is rejected and recorded.
fn refuse(state: &mut SubmitState<'_>, refusal: Refusal) -> Submission {
    let Refusal {
        source,
        stream,
        round,
        effect_id,
        op,
        reason,
        rule,
        at,
        macro_origin,
    } = refusal;
    if let Some(r) = round.and_then(|id| state.rounds.get_mut(id)) {
        // Program local streams are accounted by settle_local. A
        // Kernel builtin instead owns its stream and has no second pass.
        if r.kind != RoundKind::Program {
            r.ledger.rejected += 1;
        }
    }
    if state.local.contains(&stream) {
        state.local_events.push((stream, EventKind::EffectRejected));
    }
    let mut data = json!({"effect_id": effect_id, "op": op, "reason": reason});
    if let Some(rule) = rule {
        data["rule"] = json!(rule.id());
        data["rule_name"] = json!(rule.name());
    }
    if let Some(origin) = &macro_origin {
        let stream = origin.stream;
        add_macro_fields(&mut data, origin, stream);
        if let Some(entry) = state.macro_effects.iter_mut().find(|entry| entry.origin.stream == stream) && entry.terminal.is_none() {
            entry.terminal = Some(MacroEffectTerminal::Rejected(data["reason"].as_str().unwrap_or_default().to_owned()));
        }
    }
    state.bus.emit(
        at,
        EventKind::EffectRejected,
        Some(source),
        round.map(RoundId::get),
        data,
    );
    Submission::Failed
}

/// How long an `act` may wait in the adapter: what is left of the round's
/// shared validity/evidence deadline, or the host-wide ceiling. The same
/// anchor and evidence gate feed the kernel's hard Stale check.
fn ttl_of(
    round: Option<&crate::host::round::RoundState>,
    at: u64,
    config: &DeviceConfig,
) -> Option<u64> {
    let left = round.and_then(|r| {
        r.action_deadline_us()
            .map(|deadline| deadline.saturating_sub(at).div_ceil(1_000))
            .filter(|left| *left > 0)
    });
    match (left, config.act_ttl_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// The capability bits the source holds right now.
fn rights_of(k: &Kernel, source: Handle) -> Rights {
    const BITS: &[Rights] = &[
        Rights::FIRE,
        Rights::HID,
        Rights::TTS,
        Rights::HUD,
        Rights::VIRTUAL,
        Rights::COMMIT,
        Rights::REVOKE,
        Rights::RENEW,
        Rights::CONDITION,
        Rights::MESSAGE,
        Rights::FREQUENCY,
        Rights::CAPTURE,
        Rights::VIEW,
        Rights::INFERENCE,
        Rights::SIGNAL,
        Rights::RUN,
        Rights::DELEGATE_FRAME,
    ];
    BITS.iter().fold(Rights::default(), |rights, bit| {
        if k.permits(source, *bit) {
            rights | *bit
        } else {
            rights
        }
    })
}

/// One kernel action as the device sees it and as the security engine reads it.
struct Translated {
    request: Option<DeviceRequest>,
    effect: EffectRequest,
    /// Adapter operation name, used as the `op` field of effect events.
    op: &'static str,
    /// Why this action cannot be sent as it stands. A request that would not
    /// satisfy the adapter protocol is never sent half-formed.
    refused: Option<String>,
}

/// Translate a kernel action. Kernel coordinates are physical pixels
/// (DR-20); the adapter takes viewport CSS pixels, so the bridge divides by
/// the device pixel ratio. Every `act` carries the current scene `epoch` and
/// the remaining freshness budget as `ttl_ms`.
fn translate(
    action: &Action,
    scene: &SceneState,
    config: &DeviceConfig,
    ttl_ms: Option<u64>,
) -> Translated {
    let dpr = scene.dpr();
    let epoch = scene.epoch;
    let point = |x: i32, y: i32| Point {
        x: f64::from(x) / dpr,
        y: f64::from(y) / dpr,
    };
    let security_point = |x: i32, y: i32| security::Point {
        x: (f64::from(x) / dpr).round() as i32,
        y: (f64::from(y) / dpr).round() as i32,
    };
    let security_pair = |x: i32, y: i32, dpr: f64| {
        (
            (f64::from(x) / dpr).round() as i32,
            (f64::from(y) / dpr).round() as i32,
        )
    };
    let mut effect = EffectRequest::new(EffectOp::Click, scene.epoch, scene.revision);
    effect.scene_url = scene.url.clone();
    let mut refused = None;
    let (act, op): (ActRequest, &'static str) = match action {
        Action::Click { x, y } => {
            effect.op = EffectOp::Click;
            effect.at = Some(security_point(*x, *y));
            (ActRequest::new(ActOp::Click, epoch).with_at(point(*x, *y)), ActOp::Click.as_str())
        }
        Action::ClickObject { object } => {
            effect.op = EffectOp::Click;
            effect.object_id = Some(*object);
            (
                ActRequest::new(ActOp::Click, epoch).with_object(*object),
                ActOp::Click.as_str(),
            )
        }
        Action::DblClick { x, y } => {
            effect.op = EffectOp::DblClick;
            effect.at = Some(security_point(*x, *y));
            (
                ActRequest::new(ActOp::Dblclick, epoch).with_at(point(*x, *y)),
                ActOp::Dblclick.as_str(),
            )
        }
        Action::DblClickObject { object } => {
            effect.op = EffectOp::DblClick;
            effect.object_id = Some(*object);
            (
                ActRequest::new(ActOp::Dblclick, epoch).with_object(*object),
                ActOp::Dblclick.as_str(),
            )
        }
        Action::Type { text } => {
            // `fill` needs the object it writes into; a coordinate form is not
            // in the kernel's action set yet.
            effect.op = EffectOp::Fill;
            effect.text = Some(text.clone());
            refused = Some(
                "the adapter protocol needs an object for `fill`; use the object form".to_owned(),
            );
            (
                ActRequest::new(ActOp::Fill, epoch).with_text(text.clone()),
                ActOp::Fill.as_str(),
            )
        }
        Action::FillObject { object, text } => {
            effect.op = EffectOp::Fill;
            effect.object_id = Some(*object);
            effect.text = Some(text.clone());
            (
                ActRequest::new(ActOp::Fill, epoch)
                    .with_object(*object)
                    .with_text(text.clone()),
                ActOp::Fill.as_str(),
            )
        }
        Action::Press { code } => {
            let name = key_name(*code);
            effect.op = EffectOp::Press;
            effect.text = Some(name.clone());
            (
                ActRequest::new(ActOp::Press, epoch).with_text(name),
                ActOp::Press.as_str(),
            )
        }
        Action::KeyUp { code } => {
            let name = key_name(*code);
            effect.op = EffectOp::KeyUp;
            effect.text = Some(name.clone());
            (
                ActRequest::new(ActOp::KeyUp, epoch).with_text(name),
                ActOp::KeyUp.as_str(),
            )
        }
        Action::HoldKey { code } => {
            let name = key_name(*code);
            // The engine has no "held key" operation; a press that stays down
            // is judged as a key press.
            effect.op = EffectOp::KeyDown;
            effect.text = Some(name.clone());
            (
                ActRequest::new(ActOp::HoldKey, epoch).with_text(name),
                ActOp::HoldKey.as_str(),
            )
        }
        Action::HoldButton { button } => {
            // A held button is a press at the current pointer position, so
            // the engine's element rules apply to it as they do to a click.
            effect.op = EffectOp::Click;
            effect.button = Some(security_button(*button));
            (
                ActRequest::new(ActOp::HoldButton, epoch).with_text(button_name(*button)),
                ActOp::HoldButton.as_str(),
            )
        }
        Action::ButtonUp { button } => {
            effect.op = EffectOp::Move;
            effect.button = Some(security_button(*button));
            return Translated {
                request: Some(DeviceRequest::Release(ReleaseRequest::buttons(&[
                    mouse_button(*button),
                ]))),
                effect,
                op: "release",
                refused: None,
            };
        }
        Action::FillAt { x, y, text } => {
            effect.op = EffectOp::Fill;
            effect.at = Some(security_point(*x, *y));
            effect.text = Some(text.clone());
            (
                ActRequest::new(ActOp::Fill, epoch)
                    .with_at(point(*x, *y))
                    .with_text(text.clone()),
                ActOp::Fill.as_str(),
            )
        }
        Action::ScrollAt { x, y, dx, dy } => {
            effect.op = EffectOp::Scroll;
            effect.at = Some(security_point(*x, *y));
            (
                ActRequest::scroll(
                    Some(point(*x, *y)),
                    None,
                    f64::from(*dx),
                    f64::from(*dy),
                    epoch,
                ),
                ActOp::Scroll.as_str(),
            )
        }
        Action::Move { x, y, restore } => {
            effect.op = EffectOp::Move;
            effect.at = Some(security_point(*x, *y));
            (
                ActRequest::new(ActOp::Move, epoch)
                    .with_at(point(*x, *y))
                    .with_restore(*restore),
                ActOp::Move.as_str(),
            )
        }
        Action::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
        } => {
            // The adapter takes the start point and the end point of a
            // coordinate drag (`docs/ADAPTER-PROTOCOL.md`); the security
            // request carries both, so an approval binds to the whole action.
            effect.op = EffectOp::Drag;
            effect.at = Some(security_point(*to_x, *to_y));
            effect.from = Some(security_pair(*from_x, *from_y, dpr));
            (
                ActRequest::new(ActOp::Drag, epoch)
                    .with_from(point(*from_x, *from_y))
                    .with_at(point(*to_x, *to_y)),
                ActOp::Drag.as_str(),
            )
        }
        Action::DragObject {
            object,
            to_x,
            to_y,
        } => {
            effect.op = EffectOp::Drag;
            effect.object_id = Some(*object);
            effect.at = Some(security_point(*to_x, *to_y));
            (
                ActRequest::new(ActOp::Drag, epoch)
                    .with_object(*object)
                    .with_at(point(*to_x, *to_y)),
                ActOp::Drag.as_str(),
            )
        }
        Action::Scroll { dx, dy } => {
            // `scroll` needs a point or an object to scroll over.
            effect.op = EffectOp::Scroll;
            refused = Some(
                "the adapter protocol needs a point or an object for `scroll`; use the object form"
                    .to_owned(),
            );
            (
                ActRequest::scroll(None, None, f64::from(*dx), f64::from(*dy), epoch),
                ActOp::Scroll.as_str(),
            )
        }
        Action::ScrollObject { object, dx, dy } => {
            effect.op = EffectOp::Scroll;
            effect.object_id = Some(*object);
            (
                ActRequest::scroll(
                    None,
                    Some(*object),
                    f64::from(*dx),
                    f64::from(*dy),
                    epoch,
                ),
                ActOp::Scroll.as_str(),
            )
        }
        Action::Hover { x, y } => {
            // `hover` names the object it hovers over.
            effect.op = EffectOp::Hover;
            effect.at = Some(security_point(*x, *y));
            refused = Some(
                "the adapter protocol needs an object for `hover`; use the object form".to_owned(),
            );
            (ActRequest::new(ActOp::Hover, epoch).with_at(point(*x, *y)), ActOp::Hover.as_str())
        }
        Action::HoverObject { object } => {
            effect.op = EffectOp::Hover;
            effect.object_id = Some(*object);
            (
                ActRequest::new(ActOp::Hover, epoch).with_object(*object),
                ActOp::Hover.as_str(),
            )
        }
        Action::Focus { window, restore } => {
            // The engine has no focus operation; a focus change is judged as a
            // pointer-class effect, which needs the same capability bits.
            effect.op = EffectOp::Move;
            (
                ActRequest::new(ActOp::Focus, epoch)
                    .with_window(*window)
                    .with_restore(*restore),
                ActOp::Focus.as_str(),
            )
        }
        Action::VirtualClick { window, x, y } => {
            effect.op = EffectOp::Click;
            effect.at = Some(security_point(*x, *y));
            (
                ActRequest::new(ActOp::VirtualClick, epoch)
                    .with_window(*window)
                    .with_at(point(*x, *y)),
                ActOp::VirtualClick.as_str(),
            )
        }
        Action::Speak { text } => {
            effect.op = EffectOp::Speak;
            effect.text = Some(text.clone());
            return Translated {
                request: None,
                effect,
                op: "speak",
                refused: None,
            };
        }
        Action::Display { text } => {
            effect.op = EffectOp::Display;
            effect.text = Some(text.clone());
            return Translated {
                request: None,
                effect,
                op: "display",
                refused: None,
            };
        }
        Action::Announce { text } => {
            effect.op = EffectOp::Announce;
            effect.text = Some(text.clone());
            return Translated {
                request: None,
                effect,
                op: "announce",
                refused: None,
            };
        }
        Action::Capture => {
            effect.op = EffectOp::Capture;
            return Translated {
                request: Some(DeviceRequest::Capture(CaptureRequest {
                    format: config.capture_format.clone(),
                    quality: config.capture_quality,
                    ..CaptureRequest::default()
                })),
                effect,
                op: "capture",
                refused: None,
            };
        }
    };
    let mut act = act;
    act.ttl_ms = ttl_ms;
    Translated {
        request: Some(DeviceRequest::Act(act)),
        effect,
        op,
        refused,
    }
}

/// Element metadata of one candidate, as the security engine reads it.
fn element_of(candidate: &adapter::Candidate) -> security::Element {
    security::Element {
        object_id: candidate.object_id,
        kind: element_kind(&candidate.kind),
        label: Some(candidate.label.clone()),
        ..security::Element::default()
    }
}

fn element_kind(kind: &str) -> security::ElementKind {
    match kind {
        "button" => security::ElementKind::Button,
        "link" | "a" => security::ElementKind::Link,
        "text_input" | "input" | "textbox" => security::ElementKind::TextInput,
        "password" | "password_input" => security::ElementKind::PasswordInput,
        "textarea" | "text_area" => security::ElementKind::TextArea,
        "checkbox" => security::ElementKind::Checkbox,
        "radio" => security::ElementKind::Radio,
        "select" => security::ElementKind::Select,
        "file_input" | "file" => security::ElementKind::FileInput,
        "address_bar" => security::ElementKind::AddressBar,
        "image" | "img" => security::ElementKind::Image,
        "canvas" => security::ElementKind::Canvas,
        "video" => security::ElementKind::Video,
        _ => security::ElementKind::Other,
    }
}

/// Name of a key code for the adapter. The kernel keeps an opaque `u8`; the
/// device protocol names keys. Unknown codes are reported as `code:<n>` so the
/// device rejects them instead of guessing.
pub fn key_name(code: u8) -> String {
    let named = match code {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0D => "Enter",
        0x10 => "Shift",
        0x11 => "Control",
        0x12 => "Alt",
        0x14 => "CapsLock",
        0x1B => "Escape",
        0x20 => "Space",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x23 => "End",
        0x24 => "Home",
        0x25 => "ArrowLeft",
        0x26 => "ArrowUp",
        0x27 => "ArrowRight",
        0x28 => "ArrowDown",
        0x2D => "Insert",
        0x2E => "Delete",
        0x5B => "Meta",
        0x70..=0x7B => return format!("F{}", code - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => return (code as char).to_string(),
        _ => return format!("code:{code}"),
    };
    named.to_owned()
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

fn mouse_button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn mouse_button(button: Button) -> MouseButton {
    match button {
        Button::Left => MouseButton::Left,
        Button::Right => MouseButton::Right,
        Button::Middle | Button::X1 | Button::X2 => MouseButton::Middle,
    }
}

fn security_button(button: Button) -> security::Button {
    match button {
        Button::Left => security::Button::Left,
        Button::Right => security::Button::Right,
        Button::Middle | Button::X1 | Button::X2 => security::Button::Middle,
    }
}
