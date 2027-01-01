//! One scheduler per kernel. The host drives it on every complete call and worker reply.
//! Only resource reservations and state transitions run on the single writer.
use crate::host::intent::Resource;
use crate::{Handle, Kernel, Rights, Turn, timing::Window};
use serde::Deserialize;
mod guarded;
pub(crate) use guarded::Guards;
pub use guarded::{GuardCallback, GuardFn, GuardVerdict, Permit, Submission};

use crate::{inference::Protocol, input::Button, roi::Roi};
const VOICE: u8 = 2;
const HUD: u8 = 4;
const VIEW: u8 = 8;
const MAX_CALLS: usize = 128;
const MAX_BYTES: usize = 65536;
/// Number of higher-priority conflicting grants that may pass a ready waiting
/// call before it is promoted to a fair turn. A promoted call is served ahead
/// of every non-promoted waiter and still holds nothing until granted.
const FAIR_TURN_BYPASSES: u16 = 4;

/// Per-trigger start policy. A new dispatch alone never invalidates an action.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Freshness {
    pub max_age_us: Option<std::num::NonZeroU64>,
    pub skip_after_newer_success: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Completed(Vec<(Claim, u64)>);
impl Completed {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
    fn newer(&self, claim: Claim, origin: u64) -> bool {
        self.0
            .iter()
            .any(|&(c, n)| n > origin && c.conflicts(claim))
    }
    fn record(&mut self, claim: Claim, origin: u64) {
        if let Some((_, n)) = self.0.iter_mut().find(|(c, _)| *c == claim) {
            *n = (*n).max(origin);
        } else {
            self.0.push((claim, origin));
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Click {
        x: i32,
        y: i32,
    },
    HoldKey {
        code: u8,
    },
    HoldButton {
        button: Button,
    },
    Move {
        x: i32,
        y: i32,
        #[serde(default)]
        restore: bool,
    },
    Focus {
        window: u64,
        #[serde(default)]
        restore: bool,
    },
    VirtualClick {
        window: u64,
        x: i32,
        y: i32,
    },
    Type {
        text: String,
    },
    Speak {
        text: String,
    },
    Display {
        text: String,
    },
    Announce {
        text: String,
    },
    Capture,
    /// Press and release a key once.
    Press {
        code: u8,
    },
    KeyUp {
        code: u8,
    },
    ButtonUp {
        button: Button,
    },
    DblClick {
        x: i32,
        y: i32,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    },
    Scroll {
        dx: i32,
        dy: i32,
    },
    Hover {
        x: i32,
        y: i32,
    },
    /// Type into the element at a coordinate.
    FillAt {
        x: i32,
        y: i32,
        text: String,
    },
    /// Scroll at a coordinate.
    ScrollAt {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    },
    // Object forms. The device bridge resolves the object to its current
    // position after it holds the resource; the kernel never stores one.
    ClickObject {
        object: u64,
    },
    DblClickObject {
        object: u64,
    },
    FillObject {
        object: u64,
        text: String,
    },
    HoverObject {
        object: u64,
    },
    ScrollObject {
        object: u64,
        dx: i32,
        dy: i32,
    },
    DragObject {
        object: u64,
        to_x: i32,
        to_y: i32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Key(u8),
    Button(Button),
    Pointer,
    Click,
    /// A drag holds the pointer and the left button at once.
    Drag,
    Focus,
    Typing,
    Virtual(u64),
    Output(u8),
}
impl Claim {
    fn conflicts(self, other: Self) -> bool {
        use Claim::*;
        match (self, other) {
            (Output(a), Output(b)) => a & b != 0,
            (Virtual(a), Virtual(b)) => a == b,
            (Output(_) | Virtual(_), _) | (_, Output(_) | Virtual(_)) => false,
            (Focus, _) | (_, Focus) => true,
            (Key(_), Typing) | (Typing, Key(_)) => true,
            (Click, Pointer | Button(crate::input::Button::Left))
            | (Pointer | Button(crate::input::Button::Left), Click) => true,
            (Drag, Pointer | Button(crate::input::Button::Left) | Click)
            | (Pointer | Button(crate::input::Button::Left) | Click, Drag) => true,
            _ => self == other,
        }
    }
}

/// Whether an explicit class lease excludes one action claim. Required
/// claims are untouched: a plain click and a plain speak still run in
/// parallel because `Claim::Click` and `Claim::Output(VOICE)` do not meet.
fn class_conflicts_claim(class: Resource, claim: Claim) -> bool {
    use Claim::*;
    match class {
        // The shared physical input face: every non-output, non-virtual
        // action claim, including Focus and the keyboard/button claims.
        Resource::Hid => !matches!(claim, Output(_) | Virtual(_)),
        Resource::Virtual => matches!(claim, Virtual(_)),
        Resource::Voice => matches!(claim, Output(bits) if bits & VOICE != 0),
        Resource::Hud => matches!(claim, Output(bits) if bits & HUD != 0),
        Resource::View => matches!(claim, Output(bits) if bits & VIEW != 0),
    }
}

/// Whether one holder's explicit classes exclude another holder. Both
/// directions are checked: a new class may meet a held claim and a held
/// class may meet the new claim. Two leases of the same class are exclusive;
/// different class leases do not conflict by themselves.
fn class_conflict(claim: Claim, extras: &[Resource], other_claim: Claim, other_extras: &[Resource]) -> bool {
    extras
        .iter()
        .any(|&class| class_conflicts_claim(class, other_claim) || other_extras.contains(&class))
        || other_extras
            .iter()
            .any(|&class| class_conflicts_claim(class, claim))
}

/// Whether a held reservation excludes one waiter: the same claim conflict as
/// before (including the legacy priority stacking exception), plus explicit
/// class leases in both directions. Busy checks and fair-turn accounting use
/// this one predicate, so "conflict" means exactly "this holder blocks it".
fn reservation_conflicts(
    held_claim: Claim,
    held_extras: &[Resource],
    held_priority: u8,
    claim: Claim,
    extras: &[Resource],
    priority: u8,
) -> bool {
    let stackable = held_claim == claim
        && matches!(
            held_claim,
            Claim::Key(_) | Claim::Button(_) | Claim::Pointer | Claim::Focus
        )
        && priority < held_priority;
    (held_claim.conflicts(claim) && !stackable)
        || class_conflict(claim, extras, held_claim, held_extras)
}

impl Action {
    fn claims(&self) -> (Rights, Claim) {
        let claim = match self {
            Self::Click { .. } | Self::ClickObject { .. } => Claim::Click,
            Self::DblClick { .. } | Self::DblClickObject { .. } => Claim::Click,
            Self::Type { .. } | Self::FillObject { .. } | Self::FillAt { .. } => Claim::Typing,
            Self::HoldKey { code } | Self::KeyUp { code } | Self::Press { code } => {
                Claim::Key(*code)
            }
            Self::HoldButton { button } | Self::ButtonUp { button } => Claim::Button(*button),
            Self::Move { .. }
            | Self::Hover { .. }
            | Self::HoverObject { .. }
            | Self::Scroll { .. }
            | Self::ScrollAt { .. }
            | Self::ScrollObject { .. } => Claim::Pointer,
            Self::Drag { .. } | Self::DragObject { .. } => Claim::Drag,
            Self::Focus { .. } => Claim::Focus,
            Self::VirtualClick { window, .. } => Claim::Virtual(*window),
            Self::Speak { .. } => Claim::Output(VOICE),
            Self::Display { .. } => Claim::Output(HUD),
            Self::Announce { .. } => Claim::Output(VOICE | HUD),
            Self::Capture => Claim::Output(VIEW),
        };
        (self.builtin().rights(), claim)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    #[serde(default)]
    after: Vec<u32>,
    action: Action,
    /// Resource classes this effect explicitly declared **beyond** the
    /// classes its action already claims. Required classes stay with the
    /// action claim; only these become coarse class leases.
    #[serde(default)]
    extra_resources: Vec<Resource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stream(u64, u64);
impl Stream {
    /// Stable wire identity of this kernel stream: `(kernel id, turn sequence)`.
    /// The sequence is monotonic per kernel, so streams of concurrent macros do
    /// not collide even when their local call ids are both 1.
    pub fn parts(self) -> (u64, u64) {
        (self.0, self.1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket(Stream, u32);
impl Ticket {
    pub fn id(self) -> u32 {
        self.1
    }
    pub fn stream(self) -> Stream {
        self.0
    }
}

#[derive(Debug)]
pub struct Job {
    pub ticket: Ticket,
    pub action: Action,
    pub source: Handle,
    pub priority: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    ConditionFailed,
    Stale,
    Waiting,
    Running,
    Success,
    Failed,
    Denied,
    Skipped,
    Cancelled,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unknown,
    Closed,
    Duplicate,
    Dependency,
    Invalid,
    Limit,
    Incomplete,
    Clock,
    Busy,
    /// The host holds the turn of this stream: no new submission and no
    /// closing until it is given back.
    TurnTaken,
    /// The turn given back is not the one that was taken.
    Mismatch,
}

struct Call {
    id: u32,
    deps: u128,
    rights: Rights,
    fenced: bool,
    /// A generation-bound inherited evidence scene moved before this waiting
    /// model-stream call could start. Checked at reserve exactly like a time
    /// deadline, but per call so an LLM round's other receipts stay intact.
    scene_expired: bool,
    method: crate::entries::Builtin,
    resources: Claim,
    extra_resources: Vec<Resource>,
    action: Option<Action>,
    state: Status,
    /// A worker settled this job. Failed jobs can share a status with
    /// calls denied or cancelled before the adapter was ever invoked.
    job_reported: bool,
    /// Ready conflicting grants of strictly higher priority that passed this
    /// waiting call. Only then does it move towards a fair turn.
    bypassed: u16,
    /// When the call was promoted to a fair turn; never cleared or reduced.
    promoted_at: Option<u64>,
}

struct Round {
    any: Option<Box<crate::targets::Request>>,
    lease: Option<Box<crate::targets::Lease>>,
    track: Option<Box<crate::tracking::Click>>,
    visual: Option<Box<dyn Fn(u64) -> bool + Send + Sync>>,
    /// The authenticated Trigger whose `any`/`track` call created this
    /// delegated action. Its declared final guards are evaluated in addition
    /// to the job source's own guards after the member or tracked target has
    /// resolved to the exact Action that would be dispatched.
    guard_authority: Option<Handle>,
    /// Macro steps use separate local streams. A failed stream stays here
    /// until its runner collects it and decides the invocation's outcome.
    macro_invocation: Option<crate::macros::InvocationId>,
    origin: u64,
    deadline: Option<u64>,
    stream: Stream,
    turn: Turn,
    /// Sequence and source of the turn the host took out of this round.
    taken: Option<(u64, Handle)>,
    priority: u8,
    /// Arbitration rank, smaller first. Taken from the round's configuration
    /// snapshot (`schedule.priority` larger = earlier) or legacy `set_priority`
    /// (smaller = more urgent). `priority` above stays the legacy u8 for the
    /// input stack, layering and `Job.priority`.
    rank: i16,
    sent: u64,
    first: Option<u64>,
    action: Option<u64>,
    done: Option<u64>,
    last: u64,
    aborted: bool,
    partial: Vec<(u32, Vec<u8>)>,
    fragment: String,
    symbol_seq: Option<u64>,
    roi: Option<Roi>,
    invalid: bool,
    local: bool,
    effect: bool,
    /// The host observed a scene generation move while this non-effect LLM
    /// stream carried inherited generation-bound evidence. Existing waiting
    /// device calls expire individually; calls enqueued later inherit the flag
    /// (except Output/release cleanup). The round's time deadline and open
    /// stream lifecycle are deliberately not rewritten by that per-call rule.
    scene_expired: bool,
    calls: Vec<Call>,
    succeeded: u128,
    failed: u128,
}
impl Round {
    fn advance(&mut self, now: u64) -> Result<(), Error> {
        if now < self.last {
            return Err(Error::Clock);
        }
        self.last = now;
        Ok(())
    }
}

/// Device acknowledgement and scheduler disposition can differ after abort.
#[derive(Debug, Clone, Copy)]
pub struct Receipt {
    pub source: Handle,
    pub ticket: Ticket,
    pub at_us: u64,
    pub method: crate::entries::Builtin,
    pub reported_success: bool,
    pub status: Status,
}

/// One granted reservation: the action claim plus the explicit class leases,
/// owned together from reserve until release. A waiting call holds neither.
struct Held {
    claim: Claim,
    ticket: Ticket,
    priority: u8,
    extra_resources: Vec<Resource>,
}

#[derive(Default)]
pub(crate) struct Tools {
    receipts: std::collections::VecDeque<Receipt>,
    /// Calls whose waiting dispatch was refused Stale by the deadline gate.
    stale_effects: u64,
    receipt_limit: usize,
    rounds: Vec<Round>,
    busy: Vec<Held>,
    /// Monotonic sequence for fair-turn promotion order (smaller = earlier).
    promote_seq: u64,
}
impl Tools {
    pub(crate) fn fence(&mut self, source: Handle, b: crate::entries::Builtin) {
        for round in self.rounds.iter_mut().filter(|r| r.turn.source == source) {
            for c in &mut round.calls {
                if c.method == b {
                    c.fenced = true;
                }
            }
        }
    }
    /// Release the complete reservation of one ticket: its claim and every
    /// explicit class lease leave together. This is the single release point
    /// used by completion, guard veto and abandoned streams.
    fn release(&mut self, t: Ticket) {
        self.busy.retain(|held| held.ticket != t);
    }
    fn release_stream(&mut self, s: Stream) {
        self.busy.retain(|held| held.ticket.stream() != s);
    }
    fn get(&mut self, s: Stream) -> Result<&mut Round, Error> {
        self.rounds
            .iter_mut()
            .find(|r| r.stream == s)
            .ok_or(Error::Unknown)
    }
    /// Whether a round currently holds the turn of this sequence and source
    /// out in the host's hands.
    pub(crate) fn holds_taken(&self, sequence: u64, source: Handle) -> bool {
        self.rounds
            .iter()
            .any(|r| r.taken == Some((sequence, source)))
    }
    /// Whether a round of this sequence and source is open, taken or not.
    pub(crate) fn holds_round(&self, sequence: u64, source: Handle) -> bool {
        self.rounds
            .iter()
            .any(|r| r.turn.sequence == sequence && r.turn.source == source)
    }
}

impl Kernel {
    /// End a stream whose turn the host cannot give back, or whose aborted
    /// round could not be collected after a terminal failure.
    ///
    /// A failed hand-back (`Mismatch`) leaves the round taken for ever: the
    /// host cannot close a stream whose turn is out, and the instance would
    /// keep its permit and its admission slot for a round that never finishes.
    /// This ends that round: the stream is marked over and the instance
    /// releases what the round held. It is the host's explicit close-out for a
    /// stream it can no longer hand back.
    pub fn abandon_stream(&mut self, s: Stream) -> bool {
        let Some(index) = self.tools.rounds.iter().position(|r| r.stream == s) else {
            return false;
        };
        if self.tools.rounds[index].taken.is_none() && !self.tools.rounds[index].aborted {
            return false;
        }
        let turn = self.tools.rounds[index].turn.twin();
        let last = self.tools.rounds[index].last;
        let round = &mut self.tools.rounds[index];
        round.taken = None;
        round.aborted = true;
        round.done = Some(last);
        round.calls.clear();
        round.partial.clear();
        // The round's calls are gone, so no later job_done can acknowledge
        // them: release every reservation they may still hold here.
        self.tools.release_stream(s);
        self.complete(turn, None);
        true
    }

    /// Opt in at startup. Capacity zero disables recording.
    pub fn set_receipt_limit(&mut self, limit: usize) {
        let log = &mut self.tools.receipts;
        log.drain(..log.len().saturating_sub(limit));
        log.reserve(limit - log.len());
        self.tools.receipt_limit = limit;
    }

    /// Trusted host selects the authorized source generation and time window.
    pub fn receipts(
        &self,
        source: Handle,
        since: u64,
        through: u64,
    ) -> impl DoubleEndedIterator<Item = &Receipt> {
        self.tools
            .receipts
            .iter()
            .filter(move |e| e.source == source && (since..=through).contains(&e.at_us))
    }
    /// Trusted host declaration. Changing policy requires draining this source.
    pub fn configure_freshness(&mut self, h: Handle, policy: Freshness) -> bool {
        if !self
            .lookup(h)
            .is_some_and(|s| (s.schedule.is_some() || s.config.is_some()) && s.active == 0)
        {
            return false;
        }
        self.slots[h.slot].freshness = policy;
        true
    }
    pub fn open_stream(&mut self, turn: Turn, sent_us: u64) -> Result<Stream, Turn> {
        if turn.target() != crate::triggers::Target::Llm {
            return Err(turn);
        }
        self.open_round(turn, sent_us)
    }

    /// Hand the turn of an open stream to the host, so that intents that need
    /// a turn (management, reply, signal, call, program) can run while the
    /// stream is open. The round keeps running: jobs already dispatched stay
    /// valid and are acknowledged as usual. New submissions (`tool_chunk`,
    /// `symbol_delta`, `compact_delta`), new dispatches from this round and
    /// every closing step (`close_stream`, `abort_stream`, `collect_stream`)
    /// answer `Error::TurnTaken` until the turn is given back with
    /// `restore_stream_turn`. A round that is already taken, closed, or owned
    /// by the kernel itself (a local effect) is refused.
    pub fn take_stream_turn(&mut self, s: Stream) -> Result<Turn, Error> {
        let r = self.tools.get(s)?;
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        if r.local {
            return Err(Error::Invalid);
        }
        if r.done.is_some() {
            return Err(Error::Closed);
        }
        let twin = r.turn.twin();
        let turn = std::mem::replace(&mut r.turn, twin);
        r.taken = Some((turn.sequence, turn.source));
        Ok(turn)
    }

    /// Give the turn of a taken stream back. It has to be the turn that was
    /// taken: same sequence and same source, with whatever the host did to it
    /// in between. Anything else is refused and returned unchanged.
    #[expect(
        clippy::result_large_err,
        reason = "Hand the refused turn back by value instead of boxing it on the rare refusal"
    )]
    pub fn restore_stream_turn(&mut self, s: Stream, turn: Turn) -> Result<(), (Turn, Error)> {
        let r = match self.tools.get(s) {
            Ok(r) => r,
            Err(error) => return Err((turn, error)),
        };
        match r.taken {
            Some((sequence, source)) if sequence == turn.sequence && source == turn.source => {
                r.turn = turn;
                r.taken = None;
                Ok(())
            }
            _ => Err((turn, Error::Mismatch)),
        }
    }

    fn open_round(&mut self, turn: Turn, sent_us: u64) -> Result<Stream, Turn> {
        if turn.source.kernel != self.id {
            return Err(turn);
        }
        // A turn the host took out of its stream belongs to that round: it
        // comes back only through `restore_stream_turn`. A second handle to
        // the same round, `Turn::twin()`, opens no second round either.
        if self.tools.holds_taken(turn.sequence, turn.source)
            || self.tools.holds_round(turn.sequence, turn.source)
        {
            return Err(turn);
        }
        let stream = Stream(self.id, turn.sequence);
        // The round keeps its own configuration snapshot: a model round gets
        // the configured `schedule.priority` (larger = earlier, default 1)
        // mapped onto the internal rank; legacy slots without a config keep
        // the old default anchor 128.
        let rank = turn
            .config()
            .map_or(128, |c| 129 - i16::from(c.schedule.priority));
        // Validity is a hard budget from the opportunity/evidence anchor, not
        // from the later admission instant. The earliest evidence deadline is
        // a second, independent hard gate.
        let anchor = turn
            .evidence_us()
            .map_or(turn.opportunity_us(), |evidence| evidence.min(turn.opportunity_us()));
        let validity_deadline = self.slots[turn.source.slot]
            .freshness
            .max_age_us
            .map(|age| anchor.saturating_add(age.get()));
        let deadline = match (validity_deadline, turn.evidence_deadline_us()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.tools.rounds.push(Round {
            any: None,
            lease: None,
            track: None,
            visual: None,
            guard_authority: None,
            macro_invocation: None,
            origin: turn.sequence,
            deadline,
            stream,
            turn,
            taken: None,
            priority: 128,
            rank,
            sent: sent_us,
            first: None,
            action: None,
            done: None,
            last: sent_us,
            aborted: false,
            partial: Vec::new(),
            fragment: String::new(),
            symbol_seq: None,
            roi: None,
            invalid: false,
            local: false,
            effect: false,
            scene_expired: false,
            calls: Vec::new(),
            succeeded: 0,
            failed: 0,
        });
        Ok(stream)
    }

    /// Both intermediate effects and the final action belong to the fired
    /// invocation. Its snapshot bounds output even after a hot edit. The
    /// live permission and dispatch checks still apply independently.
    fn open_program_round(
        &mut self,
        turn: Turn,
        origin: u64,
        action: &Action,
        now: u64,
    ) -> Result<Stream, (Turn, Error)> {
        let Some(config) = turn.config() else {
            return self.open_round(turn, now).map_err(|t| (t, Error::Unknown));
        };
        let output = &config.output;
        if !action.builtin().allowed_output(&output.actions) {
            return Err((turn, Error::Invalid));
        }
        let key = (turn.source, origin);
        let Some(&used) = self.inflight.get(&key) else {
            return Err((turn, Error::Invalid));
        };
        if used >= output.max_actions {
            return Err((turn, Error::Limit));
        }
        let stream = self.open_round(turn, now).map_err(|t| (t, Error::Unknown))?;
        // Opening a stream never completes its owner. Charge only after
        // admission and never refund a queued action on failure or collection.
        *self.inflight.get_mut(&key).expect("active program invocation") = used + 1;
        Ok(stream)
    }

    /// Submit an intermediate effect. Keep the original invocation and its concurrency
    /// permit until it returns. Collect the effect with collect_local after worker ACK.
    pub fn program_effect(
        &mut self,
        owner: &Turn,
        action: Action,
        now: u64,
    ) -> Result<Stream, Error> {
        if owner.target().program_id().is_none()
            || matches!(owner.target(), crate::triggers::Target::Kernel(_))
            || !self.can_execute(owner)
            || !self.permits(owner.source, Rights::RUN | action.claims().0)
        {
            return Err(Error::Invalid);
        }
        let sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        let effect = Turn {
            fired_us: owner.fired_us,
            opportunity_us: owner.opportunity_us,
            evidence_us: owner.evidence_us,
            evidence_deadline_us: owner.evidence_deadline_us,
            evidence_generation: owner.evidence_generation,
            recipe: None,
            renew_requested: false,
            collected: false,
            staged: false,
            macro_sent: false,
            source: owner.source,
            ring: owner.ring,
            sequence,
            grace: false,
            target: owner.target,
            depth: owner.depth,
            grant: owner.grant.clone(),
            cancellation: owner.cancellation(),
            signal: None,
            carried: owner.carried.clone(),
        };
        let stream = self.open_program_round(effect, owner.sequence, &action, now)
            .map_err(|(_, error)| error)?;
        self.sequence = sequence;
        self.slots[owner.source.slot].active += 1;
        let r = self.tools.get(stream)?;
        r.effect = true;
        r.origin = owner.sequence;
        self.submit_local(stream, action, Vec::new(), now);
        Ok(stream)
    }

    /// An input already waiting when the scene changed, or a new input still
    /// based on an old change sample, must not start in the new scene. A Macro
    /// effect's local tools round inherits its scene generation but targets
    /// Macro/Llm (program_id is None); it must expire on a generation move too.
    /// Keep reservations and receipts of in-flight jobs intact. A release is
    /// cleanup, and output-only jobs do not target the document. Without an
    /// inherited generation, a non-program round keeps its prior behavior.
    ///
    /// Ordinary LLM model streams are not local effect rounds: their one open
    /// round can already hold Running/Success receipts while another raw
    /// device call is still Waiting. Rather than shortening the whole stream's
    /// deadline, mark only the waiting (and any later) physical call stale. The
    /// stream and its time deadline stay open, running receipts settle, and
    /// Output/release cleanup retains its existing exemption.
    pub(crate) fn expire_program_inputs(&mut self, only: Option<Stream>, now: u64) {
        for round in &mut self.tools.rounds {
            if only.is_some_and(|stream| stream != round.stream) {
                continue;
            }
            if !round.effect {
                if round.turn.target() != crate::triggers::Target::Llm
                    || round.turn.evidence_generation().is_none()
                {
                    continue;
                }
                round.scene_expired = true;
                for call in &mut round.calls {
                    if call.state == Status::Waiting
                        && !matches!(call.resources, Claim::Output(_))
                        && !matches!(call.action, Some(Action::KeyUp { .. } | Action::ButtonUp { .. }))
                    {
                        call.scene_expired = true;
                    }
                }
                continue;
            }
            if round.turn.target().program_id().is_none()
                && round.turn.evidence_generation().is_none()
            {
                continue;
            }
            let Some(call) = round.calls.first() else { continue };
            if call.state == Status::Waiting
                && !matches!(call.resources, Claim::Output(_))
                && !matches!(call.action, Some(Action::KeyUp { .. } | Action::ButtonUp { .. }))
            {
                round.deadline = Some(round.deadline.map_or(now, |old| old.min(now)));
            }
        }
    }

    /// Submit one device effect on behalf of a model round's macro step. The
    /// effect gets its own local kernel stream so that it passes the same
    /// permission, resource-reservation and final-validation path as any other
    /// action, while leaving the calling round's protocol stream untouched.
    pub fn macro_effect(&mut self, owner: &Turn, action: Action, now: u64) -> Result<Stream, Error> {
        self.macro_step_effect(owner, action, now, None)
    }

    pub(crate) fn macro_step_effect(
        &mut self,
        owner: &Turn,
        action: Action,
        now: u64,
        invocation: Option<crate::macros::InvocationId>,
    ) -> Result<Stream, Error> {
        // A model round's macro intent and a direct macro target both hand
        // their effects to the same local lane; a program/kernel round cannot.
        if !matches!(
            owner.target(),
            crate::triggers::Target::Llm | crate::triggers::Target::Macro { .. }
        ) || !self.can_execute(owner)
            || !self.permits(owner.source, action.claims().0)
        {
            return Err(Error::Invalid);
        }
        let sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        self.sequence = sequence;
        let effect = Turn {
            fired_us: owner.fired_us,
            opportunity_us: owner.opportunity_us,
            evidence_us: owner.evidence_us,
            evidence_deadline_us: owner.evidence_deadline_us,
            evidence_generation: owner.evidence_generation,
            recipe: None,
            renew_requested: false,
            collected: false,
            staged: false,
            macro_sent: false,
            source: owner.source,
            ring: owner.ring,
            sequence,
            grace: false,
            target: owner.target,
            depth: owner.depth,
            grant: owner.grant.clone(),
            cancellation: owner.cancellation(),
            signal: None,
            carried: owner.carried.clone(),
        };
        let stream = self.open_round(effect, now).map_err(|_| Error::Unknown)?;
        self.slots[owner.source.slot].active += 1;
        let round = self.tools.get(stream)?;
        round.effect = true;
        round.local = true;
        round.macro_invocation = invocation;
        round.origin = owner.sequence;
        self.submit_local(stream, action, Vec::new(), now);
        Ok(stream)
    }

    /// Submit a macro effect backed by a dynamic `AnyMatching` reservation so
    /// commit-point validation and task deduplication follow `TargetSet`.
    pub(crate) fn macro_step_any_effect(
        &mut self,
        owner: &Turn,
        action: Action,
        grant: &crate::targets::AnyMatching,
        task: crate::targets::TaskKey,
        now: u64,
        invocation: Option<crate::macros::InvocationId>,
        check: impl Fn(crate::targets::Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Error> {
        let Some(scoped) = grant.scoped(task) else {
            return Err(Error::Invalid);
        };
        let Some(request) = scoped.request(owner.source, check) else {
            return Err(Error::Invalid);
        };
        let stream = self.macro_step_effect(owner, action, now, invocation)?;
        let round = self.tools.get(stream)?;
        round.any = Some(Box::new(request));
        scoped.bind(stream);
        Ok(stream)
    }
    /// No target is selected until the pointer is reserved. The trusted
    /// adapter must verify that this candidate and observation are current.
    pub fn program_any_click(
        &mut self,
        turn: Turn,
        grant: &crate::targets::AnyMatching,
        now: u64,
        check: impl Fn(crate::targets::Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        self.program_any_click_leased(turn, grant, now, Vec::new(), check)
    }

    /// Any-click carrying explicit extra resource classes from the selector
    /// effect. They ride the final local click and become class leases there;
    /// a plain selector effect carries none.
    pub fn program_any_click_leased(
        &mut self,
        turn: Turn,
        grant: &crate::targets::AnyMatching,
        now: u64,
        extra_resources: Vec<Resource>,
        check: impl Fn(crate::targets::Candidate, u64) -> bool + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        let rights = Rights::VIEW | Rights::RUN | Rights::HID;
        if !matches!(
            turn.target(),
            crate::triggers::Target::Program(_) | crate::triggers::Target::Function(_)
        ) || !self.permits(turn.source, rights)
        {
            return Err(turn);
        }
        // A tool invocation is delegated by the authenticated caller. Keep
        // that caller with the round so its own final guards still apply to
        // the member chosen here, after the final coordinates are resolved.
        let authority = turn.sender();
        let Some(request) = grant.request(turn.source, check) else {
            return Err(turn);
        };
        // This only declares the resource class. No pull path can expose it.
        let stream = self.program_action_with_extras(
            turn,
            Action::Click { x: 0, y: 0 },
            now,
            extra_resources,
        )?;
        let r = self.tools.get(stream).expect("new set action");
        r.calls[0].rights = rights;
        r.any = Some(Box::new(request));
        r.guard_authority = authority;
        Ok(stream)
    }

    /// Follow a continuously visible target until device reservation. The host
    /// must return the latest authorized frame, or None on a task/window change.
    pub fn program_track_click(
        &mut self,
        turn: Turn,
        target: &crate::tracking::TrackRef,
        now: u64,
        latest: impl Fn() -> Option<crate::frames::Frame> + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        self.program_track_click_leased(turn, target, now, Vec::new(), latest)
    }

    /// Tracked click carrying explicit extra resource classes from the
    /// selector effect, bound on the final local click like any other action.
    pub fn program_track_click_leased(
        &mut self,
        turn: Turn,
        target: &crate::tracking::TrackRef,
        now: u64,
        extra_resources: Vec<Resource>,
        latest: impl Fn() -> Option<crate::frames::Frame> + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        let rights = Rights::VIEW | Rights::RUN | Rights::HID;
        if !matches!(
            turn.target(),
            crate::triggers::Target::Function(_) | crate::triggers::Target::Program(_)
        ) || !self.permits(turn.source, rights)
        {
            return Err(turn);
        }
        let Some(track) = target.bind(turn.source, now, latest) else {
            return Err(turn);
        };
        let Some(hit) = track.resolve(now) else {
            return Err(turn);
        };
        let (x, y) = hit.physical;
        // The tracked action is still originated by this authenticated caller;
        // evaluate its declared guards against the final tracked coordinates.
        let authority = turn.sender();
        let stream = self.program_action_with_extras(
            turn,
            Action::Click { x, y },
            now,
            extra_resources,
        )?;
        let round = self.tools.get(stream).expect("new tracked action");
        round.calls[0].rights = rights;
        round.track = Some(Box::new(track));
        round.guard_authority = authority;
        Ok(stream)
    }

    /// A trusted, non-blocking snapshot provider returns None if the expected
    /// window, page or task identity changed. Never capture or run inference here.
    pub fn program_icon_click(
        &mut self,
        turn: Turn,
        target: crate::vision::IconTarget,
        now: u64,
        latest: impl Fn() -> Option<crate::frames::Frame> + Send + Sync + 'static,
    ) -> Result<Stream, Turn> {
        let rights = Rights::VIEW | Rights::RUN | Rights::HID;
        if !matches!(
            turn.target(),
            crate::triggers::Target::Function(_) | crate::triggers::Target::Program(_)
        ) || !self.permits(turn.source, rights)
            || now < target.hit.captured_us
            || now - target.hit.captured_us > target.max_age_us
        {
            return Err(turn);
        }
        let (x, y) = target.hit.center();
        let stream = self.program_action(turn, Action::Click { x, y }, now)?;
        let round = self.tools.get(stream).expect("new icon action");
        round.calls[0].rights = rights;
        let until = target
            .hit
            .captured_us
            .saturating_add(target.max_age_us)
            .saturating_add(1);
        round.deadline = Some(round.deadline.map_or(until, |d| d.min(until)));
        round.visual = Some(Box::new(move |at| {
            latest().is_some_and(|f| {
                target.icon.recheck(target.hit, &f, at, target.max_age_us) == Some((x, y))
            })
        }));
        Ok(stream)
    }
    /// Consume one program result without dispatching a second turn.
    /// The host authenticates the worker and validates output before submission.
    pub fn program_action(&mut self, turn: Turn, action: Action, now: u64) -> Result<Stream, Turn> {
        self.program_action_with_extras(turn, action, now, Vec::new())
    }

    /// The same program action with explicit extra resource classes, used by
    /// the selector tool programs to bind the model's declared extra classes
    /// on the final local click. Other program actions carry none in phase 1.
    fn program_action_with_extras(
        &mut self,
        turn: Turn,
        action: Action,
        now: u64,
        extra_resources: Vec<Resource>,
    ) -> Result<Stream, Turn> {
        if turn.target() == crate::triggers::Target::Llm
            || matches!(turn.target(),crate::triggers::Target::Kernel(b) if b!=action.builtin())
            || !self.can_execute(&turn)
        {
            return Err(turn);
        }
        let origin = turn.sequence;
        let stream = self.open_program_round(turn, origin, &action, now)
            .map_err(|(turn, _)| turn)?;
        self.submit_local(stream, action, extra_resources, now);
        Ok(stream)
    }


    pub fn collect_program(
        &mut self,
        s: Stream,
        decision: crate::Decision,
    ) -> Result<(Status, crate::Outcome), Error> {
        self.collect_result(s, decision, serde_json::Value::Null)
    }
    pub fn collect_result(
        &mut self,
        s: Stream,
        decision: crate::Decision,
        result: serde_json::Value,
    ) -> Result<(Status, crate::Outcome), Error> {
        self.collect_answer(s, decision, Ok(result))
    }

    pub(crate) fn collect_answer(
        &mut self,
        s: Stream,
        decision: crate::Decision,
        answer: Result<serde_json::Value, crate::signals::DeviceFailure>,
    ) -> Result<(Status, crate::Outcome), Error> {
        let i = self
            .tools
            .rounds
            .iter()
            .position(|r| {
                r.stream == s
                    && r.local
                    && !r.effect
                    && r.turn.target() != crate::triggers::Target::Llm
            })
            .ok_or(Error::Unknown)?;
        if self.tools.rounds[i].taken.is_some() {
            return Err(Error::TurnTaken);
        }
        let state = self.tools.rounds[i].calls[0].state;
        if matches!(state, Status::Waiting | Status::Running) {
            return Err(Error::Busy);
        }
        let mut r = self.tools.rounds.remove(i);
        if !r.aborted
            && matches!(
                (state, &answer),
                (Status::Success, Ok(_)) | (Status::Failed, Err(_))
            )
        {
            self.answer(&mut r.turn, answer);
        }
        let outcome = self.complete(r.turn, (!r.aborted).then_some(decision));
        Ok((state, outcome))
    }

    /// A trusted local predicate emits a typed action without a model request.
    /// It shares the same permission, reservation and fencing path as streamed jobs.
    pub fn local_signal(
        &mut self,
        source: Handle,
        action: Action,
        now: u64,
    ) -> Result<Stream, Error> {
        if self
            .lookup(source)
            .ok_or(Error::Unknown)?
            .schedule
            .is_some()
            || self
                .lookup(source)
                .ok_or(Error::Unknown)?
                .config
                .is_some()
        {
            return Err(Error::Unknown);
        }
        let turn = self.start(source, false, now, now).ok_or(Error::Unknown)?;
        let s = self.open_stream(turn, now).expect("same kernel");
        self.submit_local(s, action, Vec::new(), now);
        Ok(s)
    }

    fn submit_local(&mut self, s: Stream, action: Action, extra_resources: Vec<Resource>, now: u64) {
        let r = self.tools.get(s).expect("new round");
        r.local = true;
        Self::enqueue(
            r,
            1,
            Command {
                after: Vec::new(),
                action,
                extra_resources,
            },
        )
        .expect("single typed action without dependencies");
        r.done = Some(now);
    }

    /// Releasing local work does not modify the LLM renewal sequence or statistics.
    pub fn collect_local(&mut self, s: Stream) -> Result<Status, Error> {
        let i = self
            .tools
            .rounds
            .iter()
            .position(|r| {
                r.stream == s
                    && r.local
                    && (r.effect || r.turn.target() == crate::triggers::Target::Llm)
            })
            .ok_or(Error::Unknown)?;
        if self.tools.rounds[i].taken.is_some() {
            return Err(Error::TurnTaken);
        }
        let state = self.tools.rounds[i].calls[0].state;
        if matches!(state, Status::Waiting | Status::Running) {
            return Err(Error::Busy);
        }
        let r = self.tools.rounds.remove(i);
        self.inflight.remove(&(r.turn.source, r.turn.sequence));
        self.release_active(r.turn.source);
        Ok(state)
    }

    /// Trusted host only. Equal priority never preempts.
    pub fn set_priority(&mut self, s: Stream, priority: u8) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        if !r.calls.is_empty() || r.done.is_some() {
            return Err(Error::Busy);
        }
        // Legacy priority has always meant "smaller is more urgent" for the
        // input stack and for layering. It is now also the arbitration rank,
        // while `Round.priority`/`Job.priority` remain the legacy u8.
        r.priority = priority;
        r.rank = i16::from(priority);
        Ok(())
    }

    pub fn first_token(&mut self, s: Stream, now: u64) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        if r.done.is_some() {
            return Err(Error::Closed);
        }
        if r.action.is_some() || r.first.is_some() {
            return Err(Error::Duplicate);
        }
        r.advance(now)?;
        r.first = Some(now);
        Ok(())
    }

    /// end marks a provider-confirmed call boundary, never just a closing brace.
    /// IDs are unique in the round. Dependencies refer to already sealed calls.
    pub fn tool_chunk(
        &mut self,
        s: Stream,
        id: u32,
        bytes: &[u8],
        end: bool,
        now: u64,
    ) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        if r.done.is_some() {
            return Err(Error::Closed);
        }
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        r.advance(now)?;
        if r.turn.profile().protocol != Protocol::Functions {
            return Err(Error::Invalid);
        }
        if r.calls.iter().any(|c| c.id == id) {
            return Err(Error::Duplicate);
        }
        let index = match r.partial.iter().position(|(n, _)| *n == id) {
            Some(i) => i,
            None => {
                if r.calls.len() + r.partial.len() >= MAX_CALLS {
                    return Err(Error::Limit);
                }
                r.partial.push((id, Vec::new()));
                r.partial.len() - 1
            }
        };
        let buf = &mut r.partial[index].1;
        if bytes.len() > MAX_BYTES - buf.len() {
            r.partial.swap_remove(index);
            return Err(Error::Limit);
        }
        buf.extend_from_slice(bytes);
        if !end {
            return Ok(());
        }
        let (_, data) = r.partial.swap_remove(index);
        let cmd: Command = serde_json::from_slice(&data).map_err(|_| Error::Invalid)?;
        Self::enqueue(r, id, cmd)
    }

    /// The host binds the snapshot used by the model before processing any output.
    pub fn bind_roi(&mut self, s: Stream, roi: Roi) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        if r.roi.is_some()
            || r.done.is_some()
            || !r.calls.is_empty()
            || !r.partial.is_empty()
            || !r.fragment.is_empty()
        {
            return Err(Error::Busy);
        }
        r.roi = Some(roi);
        Ok(())
    }

    /// One provider output_text delta at a time, in order. Replays carry the
    /// original sequence number. Repeated characters are intentional actions.
    pub fn symbol_delta(
        &mut self,
        s: Stream,
        seq: u64,
        delta: &str,
        now: u64,
    ) -> Result<usize, Error> {
        let r = self.tools.get(s)?;
        if r.done.is_some() || r.invalid {
            return Err(Error::Closed);
        }
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        if r.turn.profile().protocol != Protocol::Symbols || r.turn.recipe.is_none() {
            return Err(Error::Invalid);
        }
        if r.symbol_seq.is_some_and(|n| seq <= n) {
            return Ok(0);
        }
        r.advance(now)?;
        r.symbol_seq = Some(seq);
        let before = r.calls.len();
        r.invalid = true;
        for code in delta.chars() {
            if r.turn.renew_requested {
                return Err(Error::Invalid);
            }
            if code == '+' {
                r.turn.renew_requested = true;
                continue;
            }
            if r.calls.len() >= MAX_CALLS {
                return Err(Error::Limit);
            }
            let action = r
                .turn
                .recipe
                .as_ref()
                .and_then(|p| p.symbol(code))
                .ok_or(Error::Invalid)?;
            Self::enqueue(
                r,
                r.calls.len() as u32 + 1,
                Command {
                    after: Vec::new(),
                    action,
                    extra_resources: Vec::new(),
                },
            )?;
        }
        r.invalid = false;
        Ok(r.calls.len() - before)
    }

    /// Only pass response.output_text.delta. Never parse reasoning, user or tool text.
    /// Resolve a macro through the trusted per-turn registry, never the shell.
    pub fn compact_delta(
        &mut self,
        s: Stream,
        delta: &str,
        now: u64,
        mut resolve: impl FnMut(u32) -> Option<Action>,
    ) -> Result<usize, Error> {
        let r = self.tools.get(s)?;
        if r.done.is_some() || r.invalid {
            return Err(Error::Closed);
        }
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        if r.turn.profile().protocol != Protocol::Compact {
            return Err(Error::Invalid);
        }
        r.advance(now)?;
        let before = r.calls.len();
        for chunk in delta.split_inclusive(';') {
            let body = chunk.strip_suffix(';').unwrap_or(chunk);
            if r.fragment.len() + body.len() > MAX_BYTES {
                r.invalid = true;
                return Err(Error::Limit);
            }
            if !chunk.ends_with(';') {
                r.fragment.push_str(body);
                continue;
            }
            let direct_body = r.fragment.is_empty();
            let trimmed = if direct_body {
                body.trim()
            } else {
                r.fragment.push_str(body);
                r.fragment.trim()
            };
            if trimmed == "R" {
                r.turn.renew_requested = true;
                if !direct_body {
                    r.fragment.clear();
                }
                continue;
            }
            if r.calls.len() >= MAX_CALLS {
                r.invalid = true;
                return Err(Error::Limit);
            }
            let is_macro = trimmed.starts_with("A ");
            let recipe = r.turn.recipe.as_deref();
            let parsed = (|| -> Option<Action> {
                let (op, args) = trimmed.split_once(' ')?;
                match op {
                    "C" => {
                        let mut parts = args.split_ascii_whitespace();
                        let x = parts.next()?.parse().ok()?;
                        let y = parts.next()?.parse().ok()?;
                        if parts.next().is_some() {
                            return None;
                        }
                        Some(Action::Click { x, y })
                    }
                    "S" if !args.trim().is_empty() => Some(Action::Speak {
                        text: args.to_owned(),
                    }),
                    "A" => {
                        let id = args.parse().ok()?;
                        let action = resolve(id)?;
                        if recipe.is_some_and(|p| !p.allows_macro(id, action.builtin())) {
                            return None;
                        }
                        Some(action)
                    }
                    _ => None,
                }
            })();
            r.invalid = true;

            let action = parsed.ok_or(Error::Invalid)?;
            if !is_macro && recipe.is_some_and(|p| !p.allows_direct(action.builtin())) {
                return Err(Error::Invalid);
            }
            let id = r.calls.len() as u32 + 1;
            Self::enqueue(
                r,
                id,
                Command {
                    after: vec![],
                    action,
                    extra_resources: Vec::new(),
                },
            )?;
            if !direct_body {
                r.fragment.clear();
            }
            r.invalid = false;
        }
        Ok(r.calls.len() - before)
    }

    fn enqueue(r: &mut Round, id: u32, mut cmd: Command) -> Result<(), Error> {
        if r.turn.profile().protocol == Protocol::Functions
            && r.turn
                .recipe
                .as_ref()
                .is_some_and(|p| !p.allows_direct(cmd.action.builtin()))
        {
            return Err(Error::Invalid);
        }
        if let Some(roi) = r.roi {
            match &mut cmd.action {
                Action::Click { x, y } | Action::Move { x, y, .. } => {
                    (*x, *y) = roi.desktop(*x as u32, *y as u32).ok_or(Error::Invalid)?;
                }
                _ => {}
            }
        }
        let mut deps = 0u128;
        for parent in cmd.after {
            let i = r
                .calls
                .iter()
                .position(|c| c.id == parent)
                .ok_or(Error::Dependency)?;
            deps |= 1u128 << i;
        }
        let extra_resources = cmd.extra_resources;
        let (rights, resources) = cmd.action.claims();
        let scene_expired = r.scene_expired
            && !matches!(resources, Claim::Output(_))
            && !matches!(&cmd.action, Action::KeyUp { .. } | Action::ButtonUp { .. });
        r.calls.push(Call {
            id,
            deps,
            rights,
            fenced: false,
            scene_expired,
            method: cmd.action.builtin(),
            resources,
            extra_resources,
            action: Some(cmd.action),
            state: Status::Waiting,
            job_reported: false,
            bypassed: 0,
            promoted_at: None,
        });
        Ok(())
    }

    /// Legacy pull path only for unguarded work. Hosts with guards use
    /// dispatch_next to drain both kinds when their device adapter is ready.
    pub fn next_job(&mut self, now: u64) -> Result<Option<Job>, Error> {
        self.reserve(now, false)
    }

    /// Pick the best grantable waiting call across all rounds, atomically grant
    /// its claim and extra classes, then charge fair-turn bypasses.
    ///
    /// The static order is `rank` (smaller first), then the existing round and
    /// call order. A call passed over `FAIR_TURN_BYPASSES` times by strictly
    /// higher-priority conflicting grants is promoted: it goes before every
    /// non-promoted waiter, ordered by promotion time then arrival. Only
    /// Waiting calls whose deps already succeeded are candidates; a grant never
    /// preempts a Running holder and never crosses an unsatisfied `after`.
    fn reserve(&mut self, now: u64, inline: bool) -> Result<Option<Job>, Error> {
        struct Ready {
            round: usize,
            call: usize,
            rank: i16,
            promoted_at: Option<u64>,
            blocked: bool,
        }
        let Tools {
            rounds,
            busy,
            promote_seq,
            stale_effects,
            ..
        } = &mut self.tools;
        let mut withheld = false;
        let mut ready: Vec<Ready> = Vec::new();
        let mut transitions: Vec<(usize, usize, Status)> = Vec::new();
        let mut failed_invocations = Vec::new();
        let count = rounds.len();
        let mut horizon = count;
        for ri in 0..count {
            let r = &rounds[ri];
            if now < r.last {
                // `advance` would report a clock rollback when the old forward
                // scan reached this round; remember where that would happen.
                horizon = ri;
                break;
            }
            if r.taken.is_some() {
                // The host holds this round's turn: nothing new is dispatched
                // for it, and what is already running goes on.
                withheld |= r.calls.iter().any(|c| c.state == Status::Waiting);
                continue;
            }
            let source = r.turn.source;
            let slot = &self.slots[source.slot];
            let rights = slot.rights;
            // Simulate the old forward scan's deps cascade without committing
            // transitions the selected grant would never have reached.
            let mut failed = r.failed;
            for (ci, c) in r.calls.iter().enumerate() {
                if c.state != Status::Waiting {
                    continue;
                }
                let terminal = if c.deps & failed != 0 {
                    Some(Status::Skipped)
                } else if r.invalid
                    || c.fenced
                    || r.turn.cancelled()
                    || !rights.contains(c.rights)
                    || slot.blocked & c.method.bit() != 0
                {
                    Some(Status::Denied)
                } else if c.scene_expired
                    || r.deadline.is_some_and(|d| now >= d)
                    || slot.completed.newer(c.resources, r.origin)
                {
                    Some(Status::Stale)
                } else {
                    None
                };
                if let Some(state) = terminal {
                    transitions.push((ri, ci, state));
                    failed |= 1u128 << ci;
                    continue;
                }
                if c.deps & !r.succeeded != 0 {
                    // Unsatisfied dependencies make the call neither grantable
                    // nor eligible for fair-turn accounting.
                    continue;
                }
                if !inline
                    && (r.any.is_some()
                        || r.track.is_some()
                        || r.visual.is_some()
                        || slot.guards.has(c.method)
                        || slot.guard_specs.iter().any(|(m, _)| *m == c.method))
                {
                    continue;
                }
                let blocked = busy.iter().any(|held| {
                    reservation_conflicts(
                        held.claim,
                        &held.extra_resources,
                        held.priority,
                        c.resources,
                        &c.extra_resources,
                        r.priority,
                    )
                });
                ready.push(Ready {
                    round: ri,
                    call: ci,
                    rank: r.rank,
                    promoted_at: c.promoted_at,
                    blocked,
                });
            }
            if failed != 0
                && let Some(id) = r.macro_invocation
            {
                failed_invocations.push(id);
            }
        }
        // A veto can free the lane inside this very dispatch loop. Let the
        // runner consume the failure before a sibling can start. Do not
        // charge a fair-turn bypass or block a different invocation.
        if !failed_invocations.is_empty() {
            ready.retain(|c| {
                rounds[c.round]
                    .macro_invocation
                    .is_none_or(|id| !failed_invocations.contains(&id))
            });
        }
        let chosen = ready
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.blocked)
            .min_by(|(_, a), (_, b)| {
                let arrival = (a.round, a.call).cmp(&(b.round, b.call));
                match (a.promoted_at, b.promoted_at) {
                    (Some(x), Some(y)) => x.cmp(&y).then(arrival),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.rank.cmp(&b.rank).then(arrival),
                }
            })
            .map(|(i, _)| i);
        // Only calls before the selected grant had their terminal transition
        // applied by the old forward scan; later ones stay lazy until a pass
        // actually reaches them. Selection above still considered them all.
        let chosen_pos = chosen.map(|i| (ready[i].round, ready[i].call));
        let advance_through = match chosen_pos {
            Some((ri, _)) => ri + 1,
            None if horizon < count => horizon,
            None => count,
        };
        for (ri, ci, state) in transitions {
            let reached = match chosen_pos {
                Some((gr, gc)) => ri < gr || (ri == gr && ci < gc),
                None if horizon < count => ri < horizon,
                None => true,
            };
            if reached {
                if state == Status::Stale {
                    *stale_effects = stale_effects.saturating_add(1);
                }
                let r = &mut rounds[ri];
                r.calls[ci].state = state;
                r.failed |= 1u128 << ci;
            }
        }
        for r in &mut rounds[..advance_through] {
            r.advance(now)?;
        }
        let Some(index) = chosen else {
            return if horizon < count {
                Err(Error::Clock)
            } else if withheld {
                Err(Error::TurnTaken)
            } else {
                Ok(None)
            };
        };
        let selected = &ready[index];
        let (gr, gc, grank) = (selected.round, selected.call, selected.rank);
        let (ticket, action, source, claim, priority) = {
            let r = &mut rounds[gr];
            let c = &mut r.calls[gc];
            let ticket = Ticket(r.stream, c.id);
            let claim = c.resources;
            let priority = r.priority;
            busy.push(Held {
                claim,
                ticket,
                priority,
                extra_resources: c.extra_resources.clone(),
            });
            let action = c.action.take().expect("waiting call has an action");
            c.state = Status::Running;
            if !inline {
                r.action.get_or_insert(now);
            }
            (ticket, action, r.turn.source, claim, priority)
        };
        let extras = &busy.last().expect("held claim just pushed").extra_resources;
        // Charge only the ready waiting calls this grant truly passed over:
        // they must conflict with the granted reservation, be strictly lower
        // in static priority, and still be waiting candidates (terminal,
        // dependency-blocked, taken and guard-withheld calls are not in
        // `ready`). A promoted call keeps its place and is not demoted.
        for other in &ready {
            if other.round == gr && other.call == gc {
                continue;
            }
            if other.rank <= grank {
                continue;
            }
            let other_priority = rounds[other.round].priority;
            let l = &mut rounds[other.round].calls[other.call];
            if !reservation_conflicts(
                claim,
                extras,
                priority,
                l.resources,
                &l.extra_resources,
                other_priority,
            ) {
                continue;
            }
            l.bypassed = l.bypassed.saturating_add(1);
            if l.promoted_at.is_none() && l.bypassed >= FAIR_TURN_BYPASSES {
                l.promoted_at = Some(*promote_seq);
                *promote_seq = (*promote_seq).saturating_add(1);
            }
        }
        Ok(Some(Job {
            ticket,
            priority,
            source,
            action,
        }))
    }

    /// Recheck immediately before submitting effects. A stale reply cannot release a newer claim.
    pub fn valid_job(&self, t: Ticket) -> bool {
        if !self.live_job(t) {
            return false;
        }
        let Some(held) = self.tools.busy.iter().find(|held| held.ticket == t) else {
            return false;
        };
        !self
            .tools
            .busy
            .iter()
            .any(|other| other.claim == held.claim && other.priority < held.priority)
    }

    /// Total calls refused Stale before a device dispatch.
    pub fn stale_effects(&self) -> u64 {
        self.tools.stale_effects
    }

    /// A local program can submit effects both before and after an observation.
    /// Each stream retains the deadline in force when that action was queued.
    pub(crate) fn effect_deadline_us(&self, stream: Stream) -> Option<u64> {
        self.tools.rounds.iter().find(|r| r.stream == stream)?.deadline
    }

    /// Deadline applies to starting a physical effect, never to its cleanup.
    pub fn valid_job_at(&self, t: Ticket, now: u64) -> bool {
        self.valid_job(t)
            && self
                .tools
                .rounds
                .iter()
                .find(|r| r.stream == t.0)
                .is_some_and(|r| now >= r.last && r.deadline.is_none_or(|d| now < d))
    }

    // Reconciliation runs before job_done releases the device reservation.
    // Both tickets are layers of the same physical control.
    pub(crate) fn replaces_layer(&self, finished: Ticket, older: Ticket) -> bool {
        let round = |t: Ticket| self.tools.rounds.iter().find(|r| r.stream == t.0);
        let (Some(new), Some(old)) = (round(finished), round(older)) else {
            return false;
        };
        new.turn.source == old.turn.source
            && new.origin > old.origin
            && self.slots[new.turn.source.slot]
                .freshness
                .skip_after_newer_success
            && self.valid_job(finished)
    }

    pub(crate) fn live_job(&self, t: Ticket) -> bool {
        self.tools
            .rounds
            .iter()
            .find(|r| r.stream == t.0)
            .is_some_and(|r| {
                !r.aborted
                    && !r.invalid
                    && !r.turn.cancelled()
                    && r.calls.iter().any(|c| {
                        c.id == t.1
                            && !c.fenced
                            && c.state == Status::Running
                            && !self.slots[r.turn.source.slot]
                                .completed
                                .newer(c.resources, r.origin)
                            && self.permits(r.turn.source, c.rights)
                            && self.slots[r.turn.source.slot].blocked & c.method.bit() == 0
                    })
            })
    }

    /// Acknowledge only once the worker has stopped using all claimed resources.
    pub fn job_done(&mut self, t: Ticket, success: bool, now: u64) -> Result<(), Error> {
        let permitted = self.valid_job(t);
        let r = self.tools.get(t.0)?;
        let i = r
            .calls
            .iter()
            .position(|c| c.id == t.1)
            .ok_or(Error::Unknown)?;
        if r.calls[i].state != Status::Running {
            return Err(Error::Duplicate);
        }
        r.advance(now)?;
        if let Some(lease) = r.lease.take() {
            // Actual effect, even if the originating turn was since revoked.
            lease.finish(success);
        }
        let c = &mut r.calls[i];
        c.job_reported = true;
        if success {
            // The device applied the effect. Revocation, expiry, exhaustion or
            // an abort may have landed after dispatch; that fences new work but
            // cannot requalify what actually happened as Denied/Cancelled. The
            // receipt and the terminal status stay truthful; future dispatch
            // was already refused by `valid_job`/`valid_job_at` above.
            let slot = &mut self.slots[r.turn.source.slot];
            if permitted && slot.freshness.skip_after_newer_success {
                slot.completed.record(c.resources, r.origin);
            }
            c.state = Status::Success;
            r.succeeded |= 1u128 << i;
        } else {
            c.state = if r.aborted {
                Status::Cancelled
            } else if self.slots[r.turn.source.slot]
                .completed
                .newer(c.resources, r.origin)
            {
                Status::Stale
            } else if !permitted {
                Status::Denied
            } else {
                Status::Failed
            };
            r.failed |= 1u128 << i;
        }

        let receipt = Receipt {
            source: r.turn.source,
            ticket: t,
            at_us: now,
            method: c.method,
            reported_success: success,
            status: c.state,
        };
        if self.tools.receipt_limit > 0 {
            if self.tools.receipts.len() == self.tools.receipt_limit {
                self.tools.receipts.pop_front();
            }
            self.tools.receipts.push_back(receipt);
        }
        self.tools.release(t);
        Ok(())
    }

    /// Conservative candidates before dependencies, guards and resource arbitration.
    pub(crate) fn waiting_tickets(&self) -> impl Iterator<Item = Ticket> + '_ {
        self.tools.rounds.iter().flat_map(|r| r.calls.iter()
            .filter(|call| call.state == Status::Waiting)
            .map(|call| Ticket(r.stream, call.id)))
    }

    pub fn status(&self, s: Stream, id: u32) -> Option<Status> {
        self.find_call(s, id).map(|c| c.state)
    }

    /// Consult the call itself: a job's receipt and terminal event can
    /// both be evicted before the host checks for pre-dispatch failures.
    pub(crate) fn unreported_status(&self, s: Stream, id: u32) -> Option<Status> {
        self.find_call(s, id)
            .filter(|c| !c.job_reported)
            .map(|c| c.state)
    }

    fn find_call(&self, s: Stream, id: u32) -> Option<&Call> {
        self.tools
            .rounds
            .iter()
            .find(|r| r.stream == s)?
            .calls
            .iter()
            .find(|c| c.id == id)
    }

    pub fn close_stream(&mut self, s: Stream, now: u64) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        if r.done.is_some() {
            return Err(Error::Closed);
        }
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        if r.invalid {
            return Err(Error::Invalid);
        }
        if !r.fragment.trim().is_empty() || !r.partial.is_empty() {
            return Err(Error::Incomplete);
        }
        r.advance(now)?;
        r.done = Some(now);
        if let Some(a) = &mut self.admission {
            a.release(&r.turn);
        }
        Ok(())
    }

    /// Cancel queued work. Workers must still acknowledge in-flight actions.
    pub fn abort_stream(&mut self, s: Stream, now: u64) -> Result<(), Error> {
        let r = self.tools.get(s)?;
        r.advance(now)?;
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        r.aborted = true;
        r.done = Some(now);
        r.partial.clear();
        for c in &mut r.calls {
            if c.state == Status::Waiting {
                c.state = Status::Cancelled;
            }
        }
        Ok(())
    }

    pub fn first_action_us(&self, s: Stream) -> Option<u64> {
        let r = self.tools.rounds.iter().find(|r| r.stream == s)?;
        r.action.map(|a| a - r.sent)
    }

    /// Successful streams return their turn for context commit and lifecycle decision.
    /// Aborted streams consume the turn via fail and do not enter latency statistics.
    pub fn collect_stream(&mut self, s: Stream, stats: &mut Window) -> Result<Option<Turn>, Error> {
        let i = self
            .tools
            .rounds
            .iter()
            .position(|r| r.stream == s)
            .ok_or(Error::Unknown)?;
        let r = &self.tools.rounds[i];
        if r.local {
            return Err(Error::Invalid);
        }
        if r.taken.is_some() {
            return Err(Error::TurnTaken);
        }
        let done = r.done.ok_or(Error::Incomplete)?;
        if r.calls
            .iter()
            .any(|c| matches!(c.state, Status::Running | Status::Waiting))
        {
            return Err(Error::Busy);
        }
        let mut r = self.tools.rounds.remove(i);
        if r.aborted {
            self.fail(r.turn);
            return Ok(None);
        }
        stats.record_action(r.sent, r.first, r.action, done);
        r.turn.collected = true;
        Ok(Some(r.turn))
    }
}

